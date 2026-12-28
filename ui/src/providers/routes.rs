use crate::theme::ThemeTokens;
use eframe::egui::{self, Color32, Margin, RichText, Vec2};

use super::probe;
use super::viewport::ChildViewport;
use super::{
    Api, Confirm, Providers, Value, describe_table_row, display, json, native_compact_button,
    native_compact_button_width, native_field_label, native_help_button, projection, table,
    table_frame, table_selected_fill, table_selected_ink, text,
};
use crate::SemiboldText;
use crate::settings::native_text_area;

const PUBLIC_FIELD_LABEL_WIDTH: f32 = 89.;
const PUBLIC_SPEED_ROW_HEIGHT: f32 = 42.;

const ROUTE_PUBLIC_MODEL_ROW_PREFIX: &str = "route-public-model:";

fn route_public_model_row_key(name: &str) -> String {
    format!("{ROUTE_PUBLIC_MODEL_ROW_PREFIX}{name}")
}

/// The selectable order of the route NativeTable: every public-model group
/// row is also selectable, and the keyboard range runs across group rows and
/// route rows alike.
fn route_table_row_keys(
    groups: &[(String, Vec<usize>)],
    routes: &[(&Value, &Value)],
) -> Vec<String> {
    let mut keys = Vec::new();
    for (name, indices) in groups {
        keys.push(route_public_model_row_key(name));
        keys.extend(
            indices
                .iter()
                .map(|index| text(&routes[*index].1["id"]).to_owned()),
        );
    }
    keys
}

#[cfg(test)]
mod route_row_style_tests {
    use super::{route_public_model_row_key, route_table_row_keys};

    #[test]
    fn route_table_row_order_includes_group_headers_before_their_routes() {
        let rows = [
            (serde_json::json!({}), serde_json::json!({"id": "route-1"})),
            (serde_json::json!({}), serde_json::json!({"id": "route-2"})),
        ];
        let routes = rows.each_ref().map(|(provider, model)| (provider, model));
        let groups = vec![
            ("public-a".to_owned(), vec![0]),
            ("public-b".to_owned(), vec![1]),
        ];
        assert_eq!(
            route_table_row_keys(&groups, &routes),
            [
                route_public_model_row_key("public-a"),
                "route-1".to_owned(),
                route_public_model_row_key("public-b"),
                "route-2".to_owned(),
            ]
        );
    }

    #[test]
    fn route_table_shift_selection_spans_group_headers_and_routes() {
        let groups = vec![
            ("public-a".to_owned(), vec![0]),
            ("public-b".to_owned(), vec![1]),
        ];
        let rows = [
            (serde_json::json!({}), serde_json::json!({"id": "route-1"})),
            (serde_json::json!({}), serde_json::json!({"id": "route-2"})),
        ];
        let routes = rows.each_ref().map(|(provider, model)| (provider, model));
        let order = route_table_row_keys(&groups, &routes);
        let mut selection = super::table::Selection::default();
        selection.sync(&route_public_model_row_key("public-a"));
        let active = selection.click(
            &order,
            "route-2",
            eframe::egui::Modifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(active, "route-2");
        assert_eq!(selection.selected.len(), order.len());
    }
}

#[derive(Clone)]
struct PendingRouteAdd {
    request: u64,
    provider_id: String,
    name: String,
    added_id: Option<String>,
}

fn pending_route_add_id() -> egui::Id {
    egui::Id::new("providers-route-add-pending")
}

fn route_note_control_width(label: &str) -> f32 {
    let text: f32 = label.chars().fold(0.0, |width, character| {
        if character.is_whitespace() {
            width + 4.0
        } else if character as u32 > 0x024f {
            width + 13.0
        } else {
            width + 7.5
        }
    });
    (32.0 + text * 1.15).ceil().max(72.0)
}

fn route_note_button(ui: &mut egui::Ui, label: &str, enabled: bool, primary: bool) -> bool {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(route_note_control_width(label), 20.0), sense);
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
    let ink = if !enabled {
        ui.tokens().muted_foreground
    } else if primary {
        if focused {
            ui.tokens().primary_foreground
        } else {
            ui.tokens().foreground
        }
    } else {
        ui.tokens().foreground
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(13.0),
        ink,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response.clicked()
        || (enabled
            && response.has_focus()
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            }))
}

fn route_note_footer(
    ui: &mut egui::Ui,
    english: bool,
    saving: bool,
    save_enabled: bool,
    show_save: bool,
) -> (bool, bool) {
    let mut close_clicked = false;
    let mut save_clicked = false;
    egui::Frame::NONE
        .fill(ui.tokens().background)
        .inner_margin(Margin {
            left: 20,
            right: 20,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.set_min_height(30.0);
                ui.spacing_mut().item_spacing.x = 6.0;
                if saving {
                    ui.add(egui::Label::new(
                        RichText::new(if english {
                            "Saving…"
                        } else {
                            "正在保存…"
                        })
                        .size(13.0)
                        .color(ui.tokens().muted_foreground),
                    ));
                } else {
                    ui.add_space(1.0);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if show_save {
                        if route_note_button(
                            ui,
                            if english {
                                "Save and Close"
                            } else {
                                "保存并关闭"
                            },
                            !saving && save_enabled,
                            true,
                        ) {
                            save_clicked = true;
                        }
                        ui.add_space(6.0);
                    }
                    if route_note_button(ui, if english { "Close" } else { "关闭" }, !saving, false)
                    {
                        close_clicked = true;
                    }
                });
            });
        });
    (close_clicked, save_clicked)
}

#[derive(Default)]
pub(super) struct RouteEditState {
    pub(super) target: String,
    pub(super) name: String,
    pub(super) name_base: String,
    pub(super) upstream: String,
    pub(super) upstream_base: String,
    pub(super) order: String,
    pub(super) order_base: String,
    pub(super) concurrency: String,
    pub(super) concurrency_base: String,
    pub(super) note: String,
    pub(super) note_base: String,
    pub(super) note_open: bool,
    note_was_open: bool,
    pub(super) note_pending: Option<u64>,
    pub(super) error: Option<String>,
}

#[derive(Clone, Copy)]
struct RouteDrag {
    from: usize,
    to: usize,
    origin_y: f32,
}

#[derive(Default)]
pub(super) struct PublicEditState {
    target: String,
    name: String,
    name_base: String,
    context: String,
    context_base: String,
    drag: Option<RouteDrag>,
    pending_public_name: String,
}

impl PublicEditState {
    fn sync(&mut self, name: &str, context: Option<u64>) {
        if self.target != name {
            self.pending_public_name.clear();
            self.drag = None;
            self.target = name.to_owned();
            self.name = name.to_owned();
            self.name_base = name.to_owned();
            self.context = context.map(|value| value.to_string()).unwrap_or_default();
            self.context_base = self.context.clone();
            return;
        }
        if self.name == self.name_base && self.name_base != name {
            self.name = name.to_owned();
            self.name_base = name.to_owned();
        }
        let context = context.map(|value| value.to_string()).unwrap_or_default();
        if self.context == self.context_base && self.context_base != context {
            self.context.clone_from(&context);
            self.context_base = context;
        }
    }
}

impl RouteEditState {
    pub(super) fn sync(&mut self, provider_id: &str, model: &Value, inherited_concurrency: u64) {
        let target = format!("{provider_id}\x1f{}", text(&model["id"]));
        if self.target != target {
            self.target = target;
            let name = text(&model["model_name"]).to_owned();
            let upstream = text(&model["upstream_model"]).to_owned();
            let order = model["manual_order"]
                .as_f64()
                .or_else(|| model["effective_order"].as_f64())
                .or_else(|| model["order"].as_f64())
                .map(display_number)
                .unwrap_or_default();
            let concurrency = model["max_concurrency"]
                .as_u64()
                .map(|value| value.to_string())
                .unwrap_or_else(|| inherited_concurrency.to_string());
            self.name.clone_from(&name);
            self.name_base = name;
            self.upstream.clone_from(&upstream);
            self.upstream_base = upstream;
            self.order.clone_from(&order);
            self.order_base = order;
            self.concurrency.clone_from(&concurrency);
            self.concurrency_base = concurrency;
            self.note = text(&model["note"]).to_owned();
            self.note_base = self.note.clone();
            self.note_open = false;
            self.note_was_open = false;
            self.note_pending = None;
            self.error = None;
            return;
        }
        let name = text(&model["model_name"]).to_owned();
        if self.name == self.name_base && self.name_base != name {
            self.name.clone_from(&name);
            self.name_base = name;
        }
        let upstream = text(&model["upstream_model"]).to_owned();
        if self.upstream == self.upstream_base && self.upstream_base != upstream {
            self.upstream.clone_from(&upstream);
            self.upstream_base = upstream;
        }
        let order = model["manual_order"]
            .as_f64()
            .or_else(|| model["effective_order"].as_f64())
            .map(display_number)
            .unwrap_or_default();
        if self.order == self.order_base && self.order_base != order {
            self.order.clone_from(&order);
            self.order_base = order;
        }
        let concurrency = model["max_concurrency"]
            .as_u64()
            .map(|value| value.to_string())
            .unwrap_or_else(|| inherited_concurrency.to_string());
        if self.concurrency == self.concurrency_base && self.concurrency_base != concurrency {
            self.concurrency.clone_from(&concurrency);
            self.concurrency_base = concurrency;
        }
        let note = text(&model["note"]).to_owned();
        if !self.note_open && self.note == self.note_base && self.note_base != note {
            self.note.clone_from(&note);
            self.note_base = note;
        }
    }

    pub(super) fn show_note(&mut self, ctx: &egui::Context, api: &mut Api) {
        if !self.note_open {
            self.note_was_open = false;
            return;
        }
        let opening = !self.note_was_open;
        self.note_was_open = true;
        if let Some(id) = self.note_pending
            && let Some(result) = api.take(id)
        {
            self.note_pending = None;
            match result {
                Ok(_) => {
                    self.note_base.clone_from(&self.note);
                    self.note_open = false;
                    self.note_was_open = false;
                    return;
                }
                Err(error) => self.error = Some(error),
            }
        }
        let english = api.english();
        let mut viewport = ChildViewport::new(
            "route-note",
            "route-note",
            if english {
                "Route Note"
            } else {
                "路由备注"
            },
            [520., 320.],
            [420., 260.],
            true,
        );
        viewport.margin = [0, 0];
        let mut close_clicked = false;
        let ((), window_closed) = viewport.show(ctx, |ui, _native| {
            if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
                close_clicked = true;
            }
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let footer_height = 46.0;
            let body_height = (ui.available_height() - footer_height).max(0.0);
            let full_width = ui.available_width();
            let target = self
                .target
                .split_once('\x1f')
                .map(|(provider, model)| (provider.to_owned(), model.to_owned()));
            let saving = self.note_pending.is_some();
            if let Some((provider_id, model_id)) = target {
                let label = if english { "Note" } else { "备注" };
                let placeholder = if english {
                    "Anything you want to remember about this route."
                } else {
                    "这条路由的备注。"
                };
                let hint = if english {
                    "Stored with the route in config.yaml and synced with your backup. It appears as remark in /v1/models and is never sent upstream."
                } else {
                    "和路由一起保存在 config.yaml 并随备份同步；会作为 remark 出现在 /v1/models，不发送给上游。"
                };
                ui.allocate_ui_with_layout(
                    Vec2::new(full_width, body_height),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        crate::scroll::PersistentVertical::new()
                            .id_salt(("route-note-body", self.target.as_str()))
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
                                        let hint_galley = ui.painter().layout(
                                            hint.to_owned(),
                                            egui::FontId::proportional(12.0),
                                            ui.tokens().muted_foreground,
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
                                        let field_height = (inner_height
                                            - 14.0
                                            - 6.0
                                            - hint_galley.size().y
                                            - error_height
                                            - label_galley.size().y
                                            - 5.0)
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
                                            ("route-note-input", provider_id.as_str(), model_id.as_str()),
                                            &mut self.note,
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
                                        ui.add_space(14.0);
                                        ui.add_space(6.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(hint)
                                                    .size(12.0)
                                                    .color(ui.tokens().muted_foreground),
                                            )
                                            .wrap(),
                                        );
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
                let (close, save) = route_note_footer(
                    ui,
                    english,
                    saving,
                    self.note != self.note_base,
                    true,
                );
                close_clicked |= close;
                if save {
                    self.error = None;
                    self.note_pending = Some(api.dispatch_apply(
                        "providers_models",
                        "model.patch",
                        json!({
                            "provider_id": provider_id,
                            "model_id": model_id,
                            "changes": {"note": self.note},
                        }),
                    ));
                }
            } else {
                ui.allocate_ui_with_layout(
                    Vec2::new(full_width, body_height),
                    egui::Layout::centered_and_justified(egui::Direction::TopDown),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(if english {
                                    "Something went wrong"
                                } else {
                                    "发生错误"
                                })
                                .size(13.0)
                                .color(ui.tokens().muted_foreground),
                            )
                            .wrap(),
                        );
                    },
                );
                let (close, _) = route_note_footer(ui, english, false, false, false);
                close_clicked |= close;
            }
        });
        if close_clicked || window_closed {
            self.note.clone_from(&self.note_base);
            self.error = None;
            self.note_open = false;
            self.note_was_open = false;
        }
    }
}

fn route_provider_key_state(key: &Value) -> Option<(String, String)> {
    let id = text(&key["id"]).trim();
    let name = if text(&key["name"]).trim().is_empty() {
        text(&key["api_key_name"]).trim()
    } else {
        text(&key["name"]).trim()
    };
    (!id.is_empty() && !name.is_empty()).then(|| (id.to_owned(), name.to_owned()))
}

fn route_model_key_state(model: &Value, provider: &Value) -> Option<(String, String)> {
    let states = provider["key_states"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let key_id = text(&model["provider_key_id"]).trim();
    if let Some(found) = states
        .iter()
        .filter_map(route_provider_key_state)
        .find(|(id, _)| id == key_id)
    {
        return Some(found);
    }
    let key_name = text(&model["api_key_name"]).trim();
    if key_name.is_empty() {
        return None;
    }
    let mut matches = states
        .iter()
        .filter_map(route_provider_key_state)
        .filter(|(_, name)| name == key_name);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn selected_route_key_state(states: &[Value], selected_key: &str) -> Option<(String, String)> {
    let selected_id = selected_key
        .strip_prefix("custom:")
        .or_else(|| selected_key.strip_prefix("orphan:"))
        .unwrap_or(selected_key);
    states
        .iter()
        .filter_map(route_provider_key_state)
        .find(|(id, _)| id == selected_key || id == selected_id)
}

fn unique_route_model_name(existing: &[String], base: &str) -> String {
    let taken: Vec<String> = existing
        .iter()
        .map(|name| name.trim().to_lowercase())
        .collect();
    let mut candidate = base.trim().to_owned();
    if !taken.iter().any(|name| name == &candidate.to_lowercase()) {
        return candidate;
    }
    let base = candidate.trim().to_owned();
    let mut suffix = 2u64;
    loop {
        candidate = format!("{base}{suffix}");
        if !taken.iter().any(|name| name == &candidate.to_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn added_route_id(value: &Value) -> Option<String> {
    value
        .pointer("/action_summary/added_rows/0/id")
        .or_else(|| value.pointer("/result/action_summary/added_rows/0/id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

impl Providers {
    fn select_route_table_key(
        &mut self,
        key: &str,
        routes: &[(&Value, &Value)],
        groups: &[(String, Vec<usize>)],
    ) {
        if key.is_empty() {
            return;
        }
        if let Some(public_name) = key.strip_prefix(ROUTE_PUBLIC_MODEL_ROW_PREFIX) {
            let Some((name, indices)) = groups.iter().find(|(name, _)| name == public_name) else {
                return;
            };
            self.selected_public.clone_from(name);
            self.selected_model.clear();
            self.public_return_model.clear();
            if let Some(first) = indices.first() {
                self.selected_provider = text(&routes[*first].0["id"]).to_owned();
            }
            return;
        }
        let Some((provider, _)) = routes.iter().find(|(_, model)| text(&model["id"]) == key) else {
            return;
        };
        self.selected_model = key.to_owned();
        self.selected_provider = text(&provider["id"]).to_owned();
        self.provider_source_model.clear();
        self.provider_source_routes = false;
        self.selected_public.clear();
        self.selected_models.clear();
        self.selected_models.insert(key.to_owned());
    }

    fn poll_pending_route_add(&mut self, ctx: &egui::Context, api: &mut Api, providers: &[Value]) {
        let key = pending_route_add_id();
        let Some(mut pending) = ctx.data(|data| data.get_temp::<PendingRouteAdd>(key)) else {
            return;
        };
        if pending.added_id.is_none() {
            let Some(reply) = api.take(pending.request) else {
                return;
            };
            match reply {
                Ok(value) => {
                    pending.added_id = Some(added_route_id(&value).unwrap_or_default());
                    ctx.data_mut(|data| data.insert_temp(key, pending.clone()));
                }
                Err(_) => {
                    ctx.data_mut(|data| data.remove::<PendingRouteAdd>(key));
                    self.pending_model_name.clear();
                    return;
                }
            }
        }
        let Some(added_id) = pending.added_id.as_deref() else {
            return;
        };
        let matched = if added_id.is_empty() {
            if api.loading {
                return;
            }
            providers.iter().find_map(|provider| {
                if text(&provider["id"]) != pending.provider_id {
                    return None;
                }
                provider["models"]
                    .as_array()?
                    .iter()
                    .find(|model| text(&model["model_name"]) == pending.name)
                    .map(|model| (provider, model))
            })
        } else {
            providers.iter().find_map(|provider| {
                if text(&provider["id"]) != pending.provider_id {
                    return None;
                }
                provider["models"]
                    .as_array()?
                    .iter()
                    .find(|model| text(&model["id"]) == added_id)
                    .map(|model| (provider, model))
            })
        };
        if let Some((provider, model)) = matched {
            self.selected_provider = text(&provider["id"]).to_owned();
            self.selected_model = text(&model["id"]).to_owned();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
            self.selected_models.clear();
            self.selected_models.insert(self.selected_model.clone());
            self.selected_public.clear();
            self.public_return_model.clear();
            self.pending_model_name.clear();
            ctx.data_mut(|data| data.remove::<PendingRouteAdd>(key));
            return;
        }
        // Keep waiting while the post-dispatch snapshot is in flight.  If the
        // read has settled without this provider/model, the write did not land
        // in the document and there is no row left to select.
        if !api.loading {
            self.pending_model_name.clear();
            ctx.data_mut(|data| data.remove::<PendingRouteAdd>(key));
        }
    }

    pub(super) fn routes_workspace(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        providers: &[Value],
    ) {
        let english = api.english();
        let mut routes: Vec<(&Value, &Value)> = providers
            .iter()
            .flat_map(|provider| {
                provider["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(move |model| (provider, model))
            })
            .collect();
        let context = ui.ctx().clone();
        self.poll_pending_route_add(&context, api, providers);
        let route_add_pending = context.data(|data| {
            data.get_temp::<PendingRouteAdd>(pending_route_add_id())
                .is_some()
        });
        routes.sort_by(
            |(left_provider, left_model), (right_provider, right_model)| {
                text(&left_model["model_name"])
                    .to_lowercase()
                    .cmp(&text(&right_model["model_name"]).to_lowercase())
                    .then_with(|| {
                        left_model["order"]
                            .as_f64()
                            .unwrap_or(0.)
                            .total_cmp(&right_model["order"].as_f64().unwrap_or(0.))
                    })
                    .then_with(|| {
                        text(&left_provider["display_name"])
                            .to_lowercase()
                            .cmp(&text(&right_provider["display_name"]).to_lowercase())
                    })
                    .then_with(|| text(&left_model["id"]).cmp(text(&right_model["id"])))
            },
        );
        let all_relay_accounts = projection::relay_accounts(&api.snapshot);
        let relay_stations_snapshot =
            projection::relay_stations(&api.snapshot, &all_relay_accounts);
        if !self.selected_public.is_empty()
            && !routes
                .iter()
                .any(|(_, model)| text(&model["model_name"]) == self.selected_public)
        {
            let renamed = self.public_edit.pending_public_name.clone();
            if !renamed.is_empty()
                && routes
                    .iter()
                    .any(|(_, model)| text(&model["model_name"]) == renamed)
            {
                self.selected_public = renamed;
            } else {
                self.selected_public.clear();
            }
            self.public_edit.pending_public_name.clear();
        }
        if !self.selected_model.is_empty()
            && !routes
                .iter()
                .any(|(_, model)| text(&model["id"]) == self.selected_model)
        {
            self.selected_model.clear();
        }
        if !route_add_pending
            && self.selected_public.is_empty()
            && self.selected_model.is_empty()
            && let Some((provider, model)) = routes.first()
        {
            self.selected_model = text(&model["id"]).to_owned();
            self.selected_models.clear();
            self.selected_models.insert(self.selected_model.clone());
            self.selected_provider = text(&provider["id"]).to_owned();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }

        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        let mut positions = std::collections::HashMap::new();
        for (index, (_, model)) in routes.iter().enumerate() {
            let public_name = text(&model["model_name"]);
            if public_name.is_empty() {
                continue;
            }
            let position = *positions.entry(public_name).or_insert_with(|| {
                groups.push((public_name.to_owned(), Vec::new()));
                groups.len() - 1
            });
            groups[position].1.push(index);
        }
        groups.retain(|(name, indices)| {
            self.matches(&[name])
                || indices.iter().any(|index| {
                    let (provider, model) = routes[*index];
                    self.matches(&[
                        text(&model["upstream_model"]),
                        text(&model["model_name"]),
                        text(&provider["display_name"]),
                        text(&model["api_key_name"]),
                        text(&model["account_ref"]),
                    ])
                })
        });
        let route_row_keys = route_table_row_keys(&groups, &routes);
        let active_route_row_key = if !self.selected_public.is_empty() {
            route_public_model_row_key(&self.selected_public)
        } else {
            self.selected_model.clone()
        };
        self.route_rows.sync(&active_route_row_key);
        let selected_route_index = routes
            .iter()
            .position(|(_, model)| text(&model["id"]) == self.selected_model);
        let active_group = selected_route_index.and_then(|selected| {
            groups
                .iter()
                .find(|(_, indices)| indices.contains(&selected))
        });
        let active_group_index = selected_route_index.and_then(|selected| {
            active_group
                .and_then(|(_, indices)| indices.iter().position(|index| *index == selected))
        });
        let can_move_up = active_group_index.is_some_and(|index| index > 0);
        let can_move_down = active_group_index.is_some_and(|index| {
            active_group.is_some_and(|(_, indices)| index + 1 < indices.len())
        });
        let move_plan = |delta: isize| -> Option<(String, Vec<String>, String)> {
            let selected = selected_route_index?;
            let group = active_group?;
            let current = group.1.iter().position(|index| *index == selected)?;
            let target = current.checked_add_signed(delta)?;
            if target >= group.1.len() {
                return None;
            }
            let mut ordered = group.1.clone();
            ordered.swap(current, target);
            Some((
                text(&routes[selected].1["model_name"]).to_owned(),
                ordered
                    .into_iter()
                    .map(|index| text(&routes[index].1["id"]).to_owned())
                    .collect(),
                text(&routes[selected].1["id"]).to_owned(),
            ))
        };

        let available = ui.available_size();
        let stacked = api.is_web() && ui.ctx().content_rect().width() < 1024.;
        let inspector_width = if stacked { available.x } else { 320. };
        let list_width = if stacked {
            available.x
        } else {
            (available.x - inspector_width - 12.).max(250.)
        };
        let list_height = if stacked {
            (available.y * 0.46).max(168.)
        } else {
            available.y
        };
        let inspector_height = if stacked {
            (available.y - list_height - 12.).max(100.)
        } else {
            available.y
        };
        let layout = if stacked {
            egui::Layout::top_down(egui::Align::LEFT)
        } else {
            egui::Layout::left_to_right(egui::Align::TOP)
        };
        ui.with_layout(layout, |ui| {
            ui.spacing_mut().item_spacing.x = 0.;
            if stacked { ui.spacing_mut().item_spacing.y = 0.; }
            ui.allocate_ui_with_layout(
                Vec2::new(list_width, list_height),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    self.provider_toolbar(ui, api, "routes", true);
                    ui.add_space(4.);
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), 24.),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 0.;
                            ui.label(
                                egui::RichText::new(if english { "Routes" } else { "路由" })
                                    .semibold(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.;
                                    if route_action_button(ui, "↓", can_move_down).clicked()
                                        && let Some((public_model, route_ids, moved_id)) = move_plan(1)
                                    {
                                        self.pending.push(api.dispatch(
                        "providers_models",
                        "routes.reorder_group",
                        json!({"public_model":public_model,"route_ids":route_ids,"moved_id":moved_id}),
                    ));
                                    }
                                    if route_action_button(ui, "↑", can_move_up).clicked()
                                        && let Some((public_model, route_ids, moved_id)) = move_plan(-1)
                                    {
                                        self.pending.push(api.dispatch(
                        "providers_models",
                        "routes.reorder_group",
                        json!({"public_model":public_model,"route_ids":route_ids,"moved_id":moved_id}),
                    ));
                                    }
                                    if (!self.selected_public.is_empty()
                                        || selected_route_index.is_some())
                                        && route_action_button(ui, "−", true).clicked()
                                    {
                                        if !self.selected_public.is_empty() {
                                            let name = self.selected_public.clone();
                                            let count = routes
                                                .iter()
                                                .filter(|(_, model)| {
                                                    text(&model["model_name"]) == name
                                                })
                                                .count();
                                            self.confirm = Some(delete_public_model_confirm(
                                                &name, count, english,
                                            ));
                                        } else if let Some(index) = selected_route_index {
                                            let (provider, model) = routes[index];
                                            self.confirm = Some(delete_route_confirm(
                                                provider, model, english,
                                            ));
                                        }
                                    }
                                    let route_add_pending = ui.ctx().data(|data| {
                                        data.get_temp::<PendingRouteAdd>(pending_route_add_id())
                                            .is_some()
                                    });
                                    if !providers.is_empty()
                                        && !route_add_pending
                                        && route_action_button(ui, "+", true).clicked()
                                    {
                                        let target_provider = selected_route_index
                                            .and_then(|index| {
                                                providers.iter().find(|provider| {
                                                    text(&provider["id"])
                                                        == text(&routes[index].0["id"])
                                                })
                                            })
                                            .or_else(|| {
                                                providers.iter().find(|provider| {
                                                    text(&provider["id"]) == self.selected_provider
                                                })
                                            })
                                            .unwrap_or(&providers[0]);
                                        let target_provider_id =
                                            text(&target_provider["id"]).to_owned();
                                        let public_name = if !self.selected_public.is_empty() {
                                            self.selected_public.trim().to_owned()
                                        } else {
                                            selected_route_index
                                                .map(|index| {
                                                    text(&routes[index].1["model_name"]).to_owned()
                                                })
                                                .unwrap_or_default()
                                        };
                                        let existing_names: Vec<String> = target_provider["models"]
                                            .as_array()
                                            .into_iter()
                                            .flatten()
                                            .map(|model| {
                                                let public = text(&model["model_name"]);
                                                if public.trim().is_empty() {
                                                    text(&model["name"]).to_owned()
                                                } else {
                                                    public.to_owned()
                                                }
                                            })
                                            .collect();
                                        let name = if public_name.trim().is_empty() {
                                            unique_route_model_name(
                                                &existing_names,
                                                if english { "New model" } else { "新建模型" },
                                            )
                                        } else {
                                            public_name.trim().to_owned()
                                        };
                                        let key_states = target_provider["key_states"]
                                            .as_array()
                                            .map(Vec::as_slice)
                                            .unwrap_or_default();
                                        let inherited_key = selected_route_index
                                            .filter(|index| {
                                                text(&routes[*index].0["id"]) == target_provider_id
                                            })
                                            .and_then(|index| {
                                                route_model_key_state(
                                                    routes[index].1,
                                                    target_provider,
                                                )
                                            })
                                            .or_else(|| {
                                                selected_route_key_state(
                                                    key_states,
                                                    &self.selected_key,
                                                )
                                            })
                                            .or_else(|| {
                                                key_states
                                                    .first()
                                                    .and_then(route_provider_key_state)
                                            });
                                        let mut model = json!({
                                            "name": name,
                                            "upstream_model": public_name.trim(),
                                            "enabled": false,
                                            "order": 0,
                                        });
                                        if let Some((key_id, key_name)) = inherited_key {
                                            model["provider_key_id"] = json!(key_id);
                                            model["api_key_name"] = json!(key_name);
                                        }
                                        let request = api.dispatch(
                                            "providers_models",
                                            "model.add_many",
                                            json!({
                                                "provider_id": target_provider_id,
                                                "models": [model],
                                            }),
                                        );
                                        ui.ctx().data_mut(|data| {
                                            data.insert_temp(
                                                pending_route_add_id(),
                                                PendingRouteAdd {
                                                    request,
                                                    provider_id: target_provider_id.clone(),
                                                    name: name.clone(),
                                                    added_id: None,
                                                },
                                            );
                                        });
                                        self.selected_provider = target_provider_id;
                                        self.selected_public.clear();
                                        self.selected_model.clear();
                                        self.selected_models.clear();
                                        self.public_return_model.clear();
                                        self.pending_model_name.clear();
                                    }
                                },
                            );
                        },
                    );
                    let table_width = ui.available_width();
                    let table_height = ui.available_height().max(160.);
                    table_frame(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.;
                        ui.set_min_width((table_width - 2.).max(240.));
                        ui.set_max_width((table_width - 2.).max(240.));
                        ui.set_min_height((table_height - 2.).max(120.));
                        let (header, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 24.),
                            egui::Sense::hover(),
                        );
                        let available_columns = header.width().max(1.);
                        let minimums = [150., 96., 176., 48.];
                        let minimum_total: f32 = minimums.iter().sum();
                        let columns = if available_columns > minimum_total {
                            let slack = available_columns - minimum_total;
                            let key_extra = (slack * 0.68).ceil();
                            let upstream = minimums[0] + slack - key_extra;
                            let provider = minimums[1];
                            let key = minimums[2] + key_extra;
                            [
                                upstream,
                                provider,
                                key,
                                (available_columns - upstream - provider - key).max(1.),
                            ]
                        } else {
                            let share = available_columns / minimum_total;
                            let first = (minimums[0] * share).floor().max(1.);
                            let second = (minimums[1] * share).floor().max(1.);
                            let third = (minimums[2] * share).floor().max(1.);
                            [
                                first,
                                second,
                                third,
                                (available_columns - first - second - third).max(1.),
                            ]
                        };
                        let first_right = header.left() + columns[0];
                        let second_right = first_right + columns[1];
                        let third_right = second_right + columns[2];
                        let header_painter = ui.painter().with_clip_rect(header);
                        for x in [first_right, second_right, third_right] {
                            header_painter.vline(
                                x,
                                header.y_range(),
                                egui::Stroke::new(1_f32, ui.tokens().border),
                            );
                        }
                        for (x, label) in [
                            (
                                header.left() + 8.,
                                if english {
                                    "Upstream model"
                                } else {
                                    "上游模型"
                                },
                            ),
                            (
                                first_right + 8.,
                                if english { "Provider" } else { "供应商" },
                            ),
                            (
                                second_right + 8.,
                                if english { "Key name" } else { "密钥名" },
                            ),
                            (third_right + 8., if english { "Order" } else { "顺序" }),
                        ] {
                            header_painter.text(
                                egui::pos2(x, header.center().y),
                                egui::Align2::LEFT_CENTER,
                                label,
                                crate::table_header_font(),
                                ui.tokens().foreground,
                            );
                        }
                        header_painter.hline(
                            header.x_range(),
                            header.bottom(),
                            egui::Stroke::new(1_f32, ui.tokens().border),
                        );
                        let body_height = (table_height - 26.).max(120.);
                        crate::scroll::PersistentVertical::new()
                            .id_salt("routes-master-list")
                            .auto_shrink([false, false])
                            .min_scrolled_height(body_height)
                            .max_height(body_height)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 0.;
                                if let Some(next) =
                                    self.route_rows.keyboard(ui, &route_row_keys, "route-table")
                                {
                                    self.select_route_table_key(&next, &routes, &groups);
                                }
                                if groups.is_empty() {
                                    ui.add_space(24.);
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new(if english {
                                                "No routes configured"
                                            } else {
                                                "尚未配置线路"
                                            })
                                            .semibold(),
                                        );
                                        ui.weak(if english {
                                            "Add a provider, then add a route to one of its models."
                                        } else {
                                            "先添加供应商，再为它的模型新增线路。"
                                        });
                                    });
                                }
                                let mut credentials = std::collections::HashMap::new();
                                for (public_name, indices) in &groups {
                                    let group_key = route_public_model_row_key(public_name);
                                    let group_selected = self.route_rows.selected.contains(&group_key);
                                    let (group_rect, group_response) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), 22.),
                                        egui::Sense::click(),
                                    );
                                    describe_table_row(&group_response, group_selected, public_name);
                                    if group_selected {
                                        ui.painter().rect_filled(
                                            group_rect,
                                            0.,
                                            table_selected_fill(ui),
                                        );
                                    } else {
                                        ui.painter().rect_filled(group_rect, 0., ui.tokens().muted);
                                    }
                                    ui.painter().with_clip_rect(group_rect).text(
                                        group_rect.left_center() + Vec2::new(8., 0.),
                                        egui::Align2::LEFT_CENTER,
                                        public_name,
                                        egui::FontId::proportional(13.),
                                        table_selected_ink(ui, group_selected),
                                    );
                                    if self.route_rows.row(ui, &group_response, &group_key, "route-table") {
                                        let next = self.route_rows.click(
                                            &route_row_keys,
                                            &group_key,
                                            table::click_modifiers(ui),
                                        );
                                        self.select_route_table_key(&next, &routes, &groups);
                                    }
                                    for index in indices {
                                        let (provider, model) = routes[*index];
                                        let id = text(&model["id"]);
                                        let (rect, response) = ui.allocate_exact_size(
                                            Vec2::new(ui.available_width(), 22.),
                                            egui::Sense::click(),
                                        );
                                        if !ui.is_rect_visible(rect) {
                                            self.route_rows.row(ui, &response, id, "route-table");
                                            continue;
                                        }
                                        let upstream = text(&model["upstream_model"]);
                                        let provider_name = text(&provider["display_name"]);
                                        let (accounts, rows, slots) = credentials
                                            .entry(text(&provider["id"]))
                                            .or_insert_with(|| {
                                                let accounts = projection::provider_accounts(
                                                    provider,
                                                    &all_relay_accounts,
                                                    &relay_stations_snapshot,
                                                );
                                                let rows = projection::provided_rows(provider, &accounts, english);
                                                (accounts, rows, projection::key_slots(provider))
                                            });
                                        let credential = projection::model_key_label(
                                            model, slots, rows, accounts, english,
                                        );
                                        let selected = self.route_rows.selected.contains(id);
                                        let order = display(&model["order"]);
                                        describe_table_row(
                                            &response,
                                            selected,
                                            format!("{upstream}, {provider_name}, {credential}, {order}"),
                                        );
                                        let disabled = provider["enabled"] == false
                                            || model["enabled"] == false;
                                        if selected {
                                            ui.painter().rect_filled(
                                                rect,
                                                0.,
                                                table_selected_fill(ui),
                                            );
                                        } else if response.hovered() {
                                            ui.painter().rect_filled(rect, 0., ui.tokens().muted);
                                        }
                                        ui.painter().hline(rect.x_range(), rect.bottom()-0.5, egui::Stroke::new(1_f32, ui.tokens().border));
                                        let color = if disabled {
                                            ui.tokens().muted_foreground
                                        } else if selected {
                                            table_selected_ink(ui, true)
                                        } else {
                                            ui.tokens().foreground
                                        };
                                        for (x, end, value) in [
                                            (rect.left() + 24., first_right, upstream),
                                            (first_right + 8., second_right, provider_name),
                                            (second_right + 8., third_right, credential.as_str()),
                                        ] {
                                            let mut job = egui::text::LayoutJob::simple(
                                                value.to_owned(),
                                                egui::FontId::proportional(13.),
                                                color,
                                                (end - x - 6.).max(1.),
                                            );
                                            job.wrap.max_rows = 1;
                                            job.wrap.break_anywhere = true;
                                            let galley = ui.painter().layout_job(job);
                                            ui.painter()
                                                .with_clip_rect(egui::Rect::from_min_max(
                                                    egui::pos2(x, rect.top()),
                                                    egui::pos2(end - 2., rect.bottom()),
                                                ))
                                                .galley(
                                                    egui::pos2(
                                                        x,
                                                        rect.center().y - galley.size().y / 2.,
                                                    ),
                                                    galley,
                                                    color,
                                                );
                                        }
                                        ui.painter()
                                            .with_clip_rect(egui::Rect::from_min_max(
                                                egui::pos2(third_right, rect.top()),
                                                rect.right_bottom(),
                                            ))
                                            .text(
                                                rect.left_center()
                                                    + Vec2::new(
                                                        columns[0] + columns[1] + columns[2] + 8.,
                                                        0.,
                                                    ),
                                                egui::Align2::LEFT_CENTER,
                                                order,
                                                egui::FontId::proportional(13.),
                                                color,
                                            );
                                        if self.route_rows.row(ui, &response, &id, "route-table") {
                                            let next = self.route_rows.click(
                                                &route_row_keys,
                                                &id,
                                                table::click_modifiers(ui),
                                            );
                                            self.select_route_table_key(&next, &routes, &groups);
                                        }
                                    }
                                }
                            });
                    });
                },
            );
            ui.add_space(12.);
            ui.allocate_ui_with_layout(
                Vec2::new(inspector_width, inspector_height),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    if !self.selected_public.is_empty() {
                        let public_name = self.selected_public.clone();
                        let indices = groups
                            .iter()
                            .find(|(name, _)| name == &public_name)
                            .map(|(_, indices)| indices.clone())
                            .unwrap_or_default();
                        self.public_model_inspector(
                            ui,
                            api,
                            &public_name,
                            &indices,
                            &routes,
                            &all_relay_accounts,
                            &relay_stations_snapshot,
                            english,
                        );
                    } else if let Some(index) = selected_route_index {
                        let (provider, model) = routes[index];
                        self.route_inspector(ui, api, providers, provider, model, english, true);
                    } else {
                        ui.label(if english {
                            "No routes configured"
                        } else {
                            "没有配置线路"
                        });
                    }
                },
            );
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn public_model_inspector(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        public_name: &str,
        indices: &[usize],
        routes: &[(&Value, &Value)],
        all_relay_accounts: &[projection::RelayAccount],
        relay_stations: &[projection::RelayStation],
        english: bool,
    ) {
        let content_width = (ui.available_width() - 6.).max(200.);
        ui.set_width(content_width);
        ui.set_max_width(content_width);
        ui.spacing_mut().item_spacing = Vec2::ZERO;

        let saved_public_name = indices
            .iter()
            .map(|index| text(&routes[*index].1["model_name"]).trim())
            .find(|name| !name.is_empty())
            .unwrap_or(public_name);
        let custom_context = indices
            .iter()
            .filter_map(|index| public_context_tokens(routes[*index].1, "max_input_tokens"))
            .filter(|value| *value > 0)
            .min();
        self.public_edit.sync(public_name, custom_context);

        let model_contexts = &api.snapshot["domains"]["providers_models"]["model_contexts"];
        let context_record = public_context_record(model_contexts, saved_public_name);
        let fallback_context =
            context_record.and_then(|record| public_context_tokens(record, "context_window"));
        let recommended_context = context_record
            .and_then(|record| public_context_tokens(record, "recommended_context_window"))
            .or(fallback_context);
        let context_placeholder = format!(
            "{} {}",
            if english { "Default" } else { "留空默认" },
            public_tokens_text(custom_context.or(fallback_context), english)
        );
        let context_tip = format!(
            "{}\n{}",
            if english {
                format!(
                    "Recommended context: {}",
                    public_tokens_text(recommended_context, english)
                )
            } else {
                format!(
                    "推荐上下文：{}",
                    public_tokens_text(recommended_context, english)
                )
            },
            if english {
                "An unset public context takes the window this app publishes for the model; a GPT route on a relay keeps this app’s default rather than the API entry’s narrower cap. The recommendation is retained alongside it."
            } else {
                "未自定义公开上下文时，该值取本应用为该模型发布的默认窗口；GPT 线路经中转站提供时保留本应用的默认值，而不是该 API 条目的更窄上限。推荐值仍单独保留。"
            }
        );

        let controls_busy = api.busy || api.committing;
        let back_route = routes
            .iter()
            .find(|(_, model)| text(&model["id"]) == self.public_return_model);
        let back_target = back_route.map(|(_, model)| text(&model["id"]).to_owned());
        let back_model_name = back_route
            .map(|(_, model)| {
                let upstream = upstream_model_label(model);
                if upstream.is_empty() {
                    public_name.to_owned()
                } else {
                    upstream
                }
            })
            .unwrap_or_else(|| public_name.to_owned());
        let back_short = if english {
            "Back to model"
        } else {
            "返回模型"
        };
        let back_accessible = if english {
            format!("Back to model {back_model_name}")
        } else {
            format!("返回模型 {back_model_name}")
        };
        let link_width = if back_target.is_some() {
            super::native_navigation_link_width(ui, back_short) + 4.
        } else {
            0.
        };
        let mut back_clicked = false;
        let (header_rect, _) =
            ui.allocate_exact_size(Vec2::new(content_width, 24.), egui::Sense::hover());
        let mut header = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(header_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        header.spacing_mut().item_spacing.x = 0.;
        let title_width = (content_width - link_width - 6.).max(1.);
        header.add_sized(
            [title_width, 24.],
            egui::Label::new(
                RichText::new(public_name)
                    .size(13.)
                    .semibold()
                    .color(ui.tokens().muted_foreground),
            )
            .truncate(),
        );
        if back_target.is_some() {
            header.add_space(6.);
            let link_rect =
                egui::Rect::from_min_size(header.cursor().min, Vec2::new(link_width.max(1.), 24.));
            header.add_space(link_width);
            let response = super::native_navigation_link(
                &mut header,
                link_rect,
                ("public-model-back", back_model_name.as_str()),
                back_short,
                &back_accessible,
                !controls_busy,
            );
            back_clicked = !controls_busy && response.clicked();
        }
        if back_clicked && let Some(target) = back_target {
            self.selected_public.clear();
            if let Some((provider, _)) = back_route {
                self.selected_provider = text(&provider["id"]).to_owned();
            }
            self.selected_model = target.clone();
            self.selected_models.clear();
            self.selected_models.insert(target);
            self.public_return_model.clear();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }

        ui.add_space(6.);
        draw_divider(ui, content_width);
        ui.add_space(6.);

        ui.allocate_ui_with_layout(
            Vec2::new(content_width, 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.;
                native_field_label(
                    ui,
                    if english {
                        "Public model"
                    } else {
                        "公开模型"
                    },
                    PUBLIC_FIELD_LABEL_WIDTH,
                    26.,
                );
                ui.add_space(6.);
                let field_width = (content_width - PUBLIC_FIELD_LABEL_WIDTH - 6.).max(20.);
                let salt = format!("public-edit-name:{public_name}");
                let response = crate::settings::native_text_field(
                    ui,
                    &salt,
                    &mut self.public_edit.name,
                    field_width,
                    !controls_busy,
                    "",
                );
                if response.lost_focus() {
                    let next = self.public_edit.name.trim().to_owned();
                    if next.is_empty() {
                        self.public_edit
                            .name
                            .clone_from(&self.public_edit.name_base);
                    } else if next != self.public_edit.name_base {
                        self.public_edit.name_base.clone_from(&next);
                        self.public_edit.pending_public_name.clone_from(&next);
                        self.pending.push(api.dispatch(
                            "providers_models",
                            "public.model_patch",
                            json!({
                                "public_model": public_name,
                                "changes": {"name": next},
                            }),
                        ));
                    } else {
                        self.public_edit.name.clone_from(&next);
                    }
                }
            },
        );
        ui.add_space(4.);
        ui.allocate_ui_with_layout(
            Vec2::new(content_width, 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.;
                native_field_label(
                    ui,
                    if english {
                        "Public context"
                    } else {
                        "公开上下文"
                    },
                    PUBLIC_FIELD_LABEL_WIDTH,
                    26.,
                );
                ui.add_space(6.);
                let control_width = (content_width - PUBLIC_FIELD_LABEL_WIDTH - 6.).max(20.);
                let field_width = (control_width - 26.).max(20.);
                let salt = format!("public-edit-context:{public_name}");
                let response = crate::settings::native_text_field(
                    ui,
                    &salt,
                    &mut self.public_edit.context,
                    field_width,
                    !controls_busy,
                    &context_placeholder,
                );
                if response.lost_focus()
                    && self.public_edit.context.trim() != self.public_edit.context_base
                {
                    let raw = self.public_edit.context.trim().to_owned();
                    let value = if raw.is_empty() || raw == "0" {
                        self.public_edit.context.clear();
                        self.public_edit.context_base.clear();
                        Some(Value::Null)
                    } else if let Ok(value) = raw.parse::<u64>()
                        && value > 0
                    {
                        let normalized = value.to_string();
                        self.public_edit.context.clone_from(&normalized);
                        self.public_edit.context_base.clone_from(&normalized);
                        Some(Value::from(value))
                    } else {
                        self.public_edit
                            .context
                            .clone_from(&self.public_edit.context_base);
                        None
                    };
                    if let Some(value) = value {
                        self.pending.push(api.dispatch(
                            "providers_models",
                            "public.model_patch",
                            json!({
                                "public_model": public_name,
                                "changes": {"max_input_tokens": value},
                            }),
                        ));
                    }
                } else if response.lost_focus() {
                    self.public_edit
                        .context
                        .clone_from(&self.public_edit.context_base);
                }
                ui.add_space(6.);
                native_help_button(ui, &context_tip);
            },
        );

        ui.add_space(6.);
        draw_divider(ui, content_width);
        ui.add_space(6.);

        let mut probing_rows = Vec::with_capacity(indices.len());
        for index in indices {
            let (provider, model) = routes[*index];
            let key = probe::route_key(text(&provider["id"]), text(&model["id"]));
            let fingerprint = probe::input_fingerprint(provider, model);
            let model_id = text(&model["id"]);
            probing_rows.push(
                self.probe
                    .presentation(&key, &fingerprint, model, english)
                    .probing
                    || self
                        .speed_pending
                        .iter()
                        .any(|(_, pending_id, _)| pending_id == model_id),
            );
        }
        let any_probing = probing_rows.iter().any(|probing| *probing);
        let unavailable = controls_busy || self.speed_active || any_probing || indices.is_empty();
        let progress = self.speed_active && self.speed_public == public_name;
        let heading = if progress {
            format!("{}/{}", self.speed_done, self.speed_total)
        } else {
            format!(
                "{} · {}",
                if english { "Routes" } else { "路由" },
                indices.len()
            )
        };
        let batch_label = if english { "Test all" } else { "批量测速" };
        let batch_width = native_compact_button_width(batch_label);
        let mut start_batch = false;
        ui.allocate_ui_with_layout(
            Vec2::new(content_width, 24.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.;
                let heading_width = (content_width - batch_width - 6.).max(1.);
                ui.add_sized(
                    [heading_width, 24.],
                    egui::Label::new(
                        RichText::new(heading)
                            .size(13.)
                            .semibold()
                            .color(ui.tokens().muted_foreground),
                    )
                    .truncate(),
                );
                ui.add_space(6.);
                start_batch =
                    native_compact_button(ui, batch_label, batch_width, !unavailable, 13.)
                        .clicked();
            },
        );
        if start_batch {
            self.start_public_speed_batch(api, public_name, indices, routes);
        }

        ui.add_space(6.);
        let list_height = (ui.available_height() - 33.).max(PUBLIC_SPEED_ROW_HEIGHT + 2.);
        let inner_height = (list_height - 2.).max(1.);
        let mut reorder_request = None;
        egui::Frame::NONE
            .fill(ui.tokens().background)
            .stroke(egui::Stroke::new(1_f32, ui.tokens().border))
            .corner_radius(6.)
            .inner_margin(0.)
            .show(ui, |ui| {
                ui.set_width((content_width - 2.).max(1.));
                ui.set_min_height(inner_height);
                ui.set_max_height(inner_height);
                crate::scroll::PersistentVertical::new()
                    .id_salt(("public-speed-list", public_name))
                    .auto_shrink([false, false])
                    .max_height(inner_height)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.;
                        ui.set_width(ui.available_width());
                        for (position, index) in indices.iter().enumerate() {
                            let (provider, model) = routes[*index];
                            let provider_id = text(&provider["id"]);
                            let model_id = text(&model["id"]);
                            let accounts = projection::provider_accounts(
                                provider,
                                all_relay_accounts,
                                relay_stations,
                            );
                            let live = self
                                .speed_results
                                .iter()
                                .find(|(key, _)| key == model_id)
                                .map(|(_, success)| {
                                    if *success {
                                        let (rate, first) = self
                                            .speed_readings
                                            .get(model_id)
                                            .copied()
                                            .unwrap_or((0., 0.));
                                        LiveSpeed::Success { rate, first }
                                    } else {
                                        LiveSpeed::Failed {
                                            first: self
                                                .speed_readings
                                                .get(model_id)
                                                .map(|(_, first)| *first),
                                        }
                                    }
                                });
                            let row = public_route_row(
                                provider,
                                model,
                                public_name,
                                english,
                                &accounts,
                                probing_rows[position],
                                live,
                            );
                            let (row_rect, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width().max(1.), PUBLIC_SPEED_ROW_HEIGHT),
                                egui::Sense::hover(),
                            );
                            let dragging = self.public_edit.drag;
                            let picked = dragging.is_some_and(|drag| drag.from == position);
                            let dropping = dragging
                                .is_some_and(|drag| drag.from != position && drag.to == position);
                            if picked {
                                ui.painter().rect_filled(
                                    row_rect,
                                    0.,
                                    ui.tokens().selected_unfocused(),
                                );
                            }
                            if dropping {
                                let dragging_up = dragging.is_some_and(|drag| drag.from > position);
                                let y = if dragging_up {
                                    row_rect.top() + 1.
                                } else {
                                    row_rect.bottom() - 1.
                                };
                                ui.painter().hline(
                                    row_rect.x_range(),
                                    y,
                                    egui::Stroke::new(2_f32, ui.tokens().primary),
                                );
                            }
                            ui.painter().hline(
                                row_rect.x_range(),
                                row_rect.bottom(),
                                egui::Stroke::new(1_f32, ui.tokens().border),
                            );

                            let grip_rect = egui::Rect::from_min_size(
                                row_rect.min,
                                Vec2::new(26., PUBLIC_SPEED_ROW_HEIGHT),
                            );
                            let draggable = !unavailable && indices.len() > 1;
                            let grip_id = egui::Id::new((
                                "public-speed-grip",
                                public_name,
                                provider_id,
                                model_id,
                            ));
                            let grip = ui.interact(
                                grip_rect,
                                grip_id,
                                if draggable {
                                    egui::Sense::click_and_drag()
                                } else {
                                    egui::Sense::hover()
                                },
                            );
                            let drag_label = if english {
                                format!("Drag to reorder {}", row.provider_name)
                            } else {
                                format!("拖动调整 {} 的顺序", row.provider_name)
                            };
                            grip.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    draggable,
                                    drag_label.as_str(),
                                )
                            });
                            if draggable && grip.dragged() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                            } else if draggable && grip.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                            }
                            ui.painter().text(
                                grip_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "⠿",
                                egui::FontId::proportional(16.),
                                ui.tokens().muted_foreground,
                            );

                            let label_font = egui::FontId::proportional(13.);
                            let meta_font = egui::FontId::proportional(12.);
                            let numbers_natural = ui
                                .painter()
                                .layout_no_wrap(
                                    row.status.clone(),
                                    label_font.clone(),
                                    ui.tokens().foreground,
                                )
                                .size()
                                .x
                                .max(
                                    ui.painter()
                                        .layout_no_wrap(
                                            row.meta.clone(),
                                            meta_font.clone(),
                                            ui.tokens().muted_foreground,
                                        )
                                        .size()
                                        .x,
                                );
                            let numbers_width = numbers_natural.min(row_rect.width() * 0.46).ceil();
                            let numbers_rect = egui::Rect::from_min_max(
                                egui::pos2(row_rect.right() - 10. - numbers_width, row_rect.top()),
                                egui::pos2(row_rect.right() - 10., row_rect.bottom()),
                            );
                            let identity_rect = egui::Rect::from_min_max(
                                egui::pos2(row_rect.left() + 26., row_rect.top()),
                                egui::pos2(
                                    (numbers_rect.left() - 6.).max(row_rect.left() + 27.),
                                    row_rect.bottom(),
                                ),
                            );
                            paint_truncated_line(
                                ui,
                                egui::Rect::from_min_max(
                                    egui::pos2(identity_rect.left(), row_rect.top() + 4.),
                                    egui::pos2(identity_rect.right(), row_rect.top() + 20.),
                                ),
                                &row.provider_name,
                                label_font.clone(),
                                ui.tokens().foreground,
                            );
                            if !row.detail.is_empty() {
                                let detail = middle_ellipsis(
                                    &row.detail,
                                    identity_rect.width().max(1.),
                                    |candidate| {
                                        ui.painter()
                                            .layout_no_wrap(
                                                candidate.to_owned(),
                                                meta_font.clone(),
                                                ui.tokens().muted_foreground,
                                            )
                                            .size()
                                            .x
                                    },
                                );
                                paint_truncated_line(
                                    ui,
                                    egui::Rect::from_min_max(
                                        egui::pos2(identity_rect.left(), row_rect.top() + 21.),
                                        egui::pos2(identity_rect.right(), row_rect.top() + 37.),
                                    ),
                                    &detail,
                                    meta_font.clone(),
                                    ui.tokens().muted_foreground,
                                );
                            }
                            paint_truncated_line_right(
                                ui,
                                egui::Rect::from_min_max(
                                    egui::pos2(numbers_rect.left(), row_rect.top() + 4.),
                                    egui::pos2(numbers_rect.right(), row_rect.top() + 20.),
                                ),
                                &row.status,
                                label_font,
                                if row.failed {
                                    ui.tokens().destructive
                                } else {
                                    ui.tokens().foreground
                                },
                            );
                            paint_truncated_line_right(
                                ui,
                                egui::Rect::from_min_max(
                                    egui::pos2(numbers_rect.left(), row_rect.top() + 21.),
                                    egui::pos2(numbers_rect.right(), row_rect.top() + 37.),
                                ),
                                &row.meta,
                                meta_font,
                                ui.tokens().muted_foreground,
                            );

                            if draggable && grip.drag_started() {
                                let origin_y = grip
                                    .interact_pointer_pos()
                                    .map_or(row_rect.center().y, |position| position.y);
                                self.public_edit.drag = Some(RouteDrag {
                                    from: position,
                                    to: position,
                                    origin_y,
                                });
                            }
                            if draggable
                                && grip.dragged()
                                && let Some(pointer) = grip.interact_pointer_pos()
                                && let Some(mut drag) = self.public_edit.drag
                            {
                                let offset = ((pointer.y - drag.origin_y) / PUBLIC_SPEED_ROW_HEIGHT)
                                    .round() as isize;
                                drag.to = (drag.from as isize + offset)
                                    .clamp(0, indices.len().saturating_sub(1) as isize)
                                    as usize;
                                self.public_edit.drag = Some(drag);
                            }
                            if draggable
                                && grip.drag_stopped()
                                && let Some(drag) = self.public_edit.drag.take()
                                && drag.from != drag.to
                            {
                                reorder_request = Some((drag.from, drag.to));
                            }
                        }
                    });
            });
        if self.public_edit.drag.is_some() && !ui.input(|input| input.pointer.primary_down()) {
            self.public_edit.drag = None;
        }
        if let Some((from, to)) = reorder_request {
            if let Some((route_ids, moved_id)) = reorder_route_ids(routes, indices, from, to) {
                self.pending.push(api.dispatch(
                    "providers_models",
                    "routes.reorder_group",
                    json!({
                        "public_model": public_name,
                        "route_ids": route_ids,
                        "moved_id": moved_id,
                    }),
                ));
            }
        }

        ui.add_space(6.);
        let (hint_rect, _) =
            ui.allocate_exact_size(Vec2::new(content_width, 15.), egui::Sense::hover());
        paint_truncated_line(
            ui,
            hint_rect,
            if english {
                "Drag handles to reorder. × Multiplier · # Manual"
            } else {
                "拖动左侧手柄调整顺序。× 跟随倍率，# 手动。"
            },
            egui::FontId::proportional(12.),
            ui.tokens().muted_foreground,
        );
        ui.add_space(12.);
    }

    fn start_public_speed_batch(
        &mut self,
        api: &mut Api,
        public_name: &str,
        indices: &[usize],
        routes: &[(&Value, &Value)],
    ) {
        self.speed_pending.clear();
        self.speed_queue.clear();
        self.speed_results.clear();
        self.speed_readings.clear();
        self.speed_public = public_name.to_owned();
        self.speed_active = true;
        self.speed_failed = false;
        self.speed_done = 0;
        self.speed_total = indices.len();
        for index in indices {
            let (provider, model) = routes[*index];
            self.speed_queue.push((
                text(&provider["id"]).to_owned(),
                text(&model["id"]).to_owned(),
                public_name.to_owned(),
            ));
        }
        while self.speed_pending.len() < 3 && !self.speed_queue.is_empty() {
            let (provider, id, _) = self.speed_queue.remove(0);
            let request = api.ipc(
                "probe",
                json!({
                    "domain": "providers_models",
                    "kind": "speed",
                    "model_id": id,
                    "provider_id": provider,
                }),
            );
            self.speed_pending.push((request, id, 0.));
        }
    }
}

fn delete_public_model_confirm(name: &str, count: usize, english: bool) -> Confirm {
    Confirm::with_details(
        if english {
            format!("Delete public model {name}?")
        } else {
            format!("删除公开模型 {name}?")
        },
        if english {
            format!(
                "Removes every route serving this public model ({count} in total, parked ones included). Clients no longer see the model; remote station keys are kept."
            )
        } else {
            format!(
                "将删除所有为该公开模型提供上游的路由（共 {count} 条，含已停用的）。客户端将不再看到该模型；远端站点密钥保留。"
            )
        },
        if english {
            "Delete".into()
        } else {
            "删除".into()
        },
        if english {
            "Cancel".into()
        } else {
            "取消".into()
        },
        true,
        "public.model_delete",
        json!({"public_model":name}),
    )
}

#[derive(Clone, Copy, Debug)]
enum LiveSpeed {
    Success { rate: f64, first: f64 },
    Failed { first: Option<f64> },
}

#[derive(Clone, Debug)]
struct PublicSpeedText {
    status: String,
    meta: String,
    failed: bool,
}

#[derive(Clone, Debug)]
struct PublicRouteRow {
    provider_name: String,
    detail: String,
    status: String,
    meta: String,
    failed: bool,
}

fn route_speed(speed: &Value) -> Option<f64> {
    let rate = speed["output_token_count_per_second"].as_f64()?;
    let first = speed["first_token_seconds"].as_f64()?;
    (speed["status"] == "ok" && rate.is_finite() && rate > 0. && first.is_finite() && first >= 0.)
        .then_some(rate)
}

fn effective_order_text(model: &Value) -> String {
    let order = model["effective_order"]
        .as_f64()
        .or_else(|| model["order"].as_f64())
        .unwrap_or(0.);
    display_number(order)
}

fn public_speed_text(
    model: &Value,
    english: bool,
    probing: bool,
    live: Option<LiveSpeed>,
) -> PublicSpeedText {
    let stored = &model["probe"];
    let stored_speed = &stored["speed_test"];
    let stored_status = stored_speed["status"].as_str().unwrap_or_default();
    let (rate, first, failed) = if probing {
        (None, None, false)
    } else {
        match live {
            Some(LiveSpeed::Success { rate, first }) => (Some(rate), Some(first), false),
            Some(LiveSpeed::Failed { first }) => (None, first, true),
            None => (
                route_speed(stored_speed),
                stored_speed["first_token_seconds"]
                    .as_f64()
                    .filter(|first| first.is_finite() && *first >= 0.),
                !stored_status.is_empty() || stored["ok"] == false,
            ),
        }
    };
    let status = if probing {
        "…".to_owned()
    } else if let Some(rate) = rate {
        format!("{rate:.1} tok/s")
    } else if failed {
        if english {
            "Speed unavailable"
        } else {
            "测速不可用"
        }
        .to_owned()
    } else {
        "—".to_owned()
    };
    let following = model["order_mode"] == "relay_multiplier";
    let mut meta = format!(
        "{}{}",
        if following { "×" } else { "#" },
        effective_order_text(model)
    );
    if let Some(first) = first {
        let ttft = (first * 1000.).round() as i64;
        meta.push_str(&format!(
            " · {}",
            if english {
                format!("First output {ttft} ms")
            } else {
                format!("首输出 {ttft} ms")
            }
        ));
    }
    PublicSpeedText {
        status,
        meta,
        failed: rate.is_none() && failed,
    }
}

fn public_route_detail(upstream: &str, credential: &str, public_name: &str) -> String {
    let mut parts = Vec::new();
    if !upstream.trim().is_empty() && upstream.trim() != public_name.trim() {
        parts.push(upstream.trim());
    }
    if !credential.trim().is_empty() {
        parts.push(credential.trim());
    }
    parts.join(" · ")
}

fn display_upstream_model(value: &str) -> &str {
    let value = value.trim();
    let Some((prefix, rest)) = value.split_once('/') else {
        return value;
    };
    if prefix.eq_ignore_ascii_case("openai")
        || prefix.eq_ignore_ascii_case("anthropic")
        || prefix.eq_ignore_ascii_case("chatgpt")
    {
        rest.trim()
    } else {
        value
    }
}

fn upstream_model_label(model: &Value) -> String {
    let raw = text(&model["upstream_model"]);
    let raw = if raw.is_empty() {
        text(&model["litellm_model"])
    } else {
        raw
    };
    display_upstream_model(raw).to_owned()
}

fn reorder_route_ids(
    routes: &[(&Value, &Value)],
    indices: &[usize],
    from: usize,
    to: usize,
) -> Option<(Vec<String>, String)> {
    if from == to {
        return None;
    }
    let moved = *indices.get(from)?;
    indices.get(to)?;
    let mut ordered = indices.to_vec();
    ordered.remove(from);
    ordered.insert(to, moved);
    let moved_id = text(&routes[moved].1["id"]).to_owned();
    let route_ids = ordered
        .into_iter()
        .map(|index| text(&routes[index].1["id"]).to_owned())
        .collect();
    Some((route_ids, moved_id))
}

#[allow(clippy::too_many_arguments)]
fn public_route_row(
    provider: &Value,
    model: &Value,
    public_name: &str,
    english: bool,
    accounts: &[projection::RelayAccount],
    probing: bool,
    live: Option<LiveSpeed>,
) -> PublicRouteRow {
    let provider_name = {
        let display = text(&provider["display_name"]).trim();
        if !display.is_empty() {
            display.to_owned()
        } else {
            let name = text(&provider["name"]).trim();
            if !name.is_empty() {
                name.to_owned()
            } else if english {
                "New provider".to_owned()
            } else {
                "新建供应商".to_owned()
            }
        }
    };
    let provided = projection::provided_rows(provider, accounts, english);
    let slots = projection::key_slots(provider);
    let credential = projection::model_key_label(model, &slots, &provided, accounts, english);
    let detail = public_route_detail(&upstream_model_label(model), &credential, public_name);
    let speed = public_speed_text(model, english, probing, live);
    PublicRouteRow {
        provider_name,
        detail,
        status: speed.status,
        meta: speed.meta,
        failed: speed.failed,
    }
}

fn group_digits(value: u64) -> String {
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

fn public_tokens_text(value: Option<u64>, english: bool) -> String {
    match value {
        Some(0) => if english {
            "Not available"
        } else {
            "不可用"
        }
        .to_owned(),
        Some(value) => group_digits(value),
        None => if english { "None" } else { "无" }.to_owned(),
    }
}

fn public_context_record<'a>(contexts: &'a Value, public_name: &str) -> Option<&'a Value> {
    if let Some(record) = contexts.get(public_name)
        && record.is_object()
    {
        return Some(record);
    }
    let trimmed = public_name.trim();
    if trimmed != public_name
        && let Some(record) = contexts.get(trimmed)
        && record.is_object()
    {
        return Some(record);
    }
    None
}

fn public_context_tokens(record: &Value, key: &str) -> Option<u64> {
    let value = &record[key];
    if let Some(tokens) = value.as_u64() {
        return Some(tokens);
    }
    if let Some(tokens) = value
        .as_str()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|tokens| tokens.is_finite() && *tokens >= 0.)
    {
        return Some(tokens.round() as u64);
    }
    value
        .as_f64()
        .filter(|tokens| tokens.is_finite() && *tokens >= 0.)
        .map(|tokens| tokens.round() as u64)
}

fn middle_ellipsis(text: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> String {
    if max_width <= 0. || text.is_empty() {
        return String::new();
    }
    if measure(text) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 1 {
        return "…".to_owned();
    }
    let candidate = |keep: usize| -> String {
        let prefix = (keep + 1) / 2;
        let suffix = keep / 2;
        let start: String = chars.iter().take(prefix).collect();
        let end: String = chars.iter().skip(chars.len() - suffix).collect();
        format!("{start}…{end}")
    };
    let mut low = 0usize;
    let mut high = chars.len() - 1;
    while low < high {
        let mid = (low + high + 1) / 2;
        if measure(&candidate(mid)) <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    candidate(low)
}

fn paint_truncated_line(
    ui: &egui::Ui,
    rect: egui::Rect,
    label: &str,
    font: egui::FontId,
    color: Color32,
) {
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.));
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.),
        galley,
        color,
    );
}

fn paint_truncated_line_right(
    ui: &egui::Ui,
    rect: egui::Rect,
    label: &str,
    font: egui::FontId,
    color: Color32,
) {
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.));
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(
            rect.right() - galley.size().x,
            rect.center().y - galley.size().y / 2.,
        ),
        galley,
        color,
    );
}

fn draw_divider(ui: &mut egui::Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.), egui::Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        egui::Stroke::new(1_f32, ui.tokens().border),
    );
}

fn delete_route_confirm(provider: &Value, model: &Value, english: bool) -> Confirm {
    let upstream = {
        let value = text(&model["upstream_model"]).trim();
        if value.is_empty() {
            if english {
                "Not available"
            } else {
                "不可用"
            }
        } else {
            value
        }
    };
    let model_name = {
        let value = text(&model["model_name"]).trim();
        if value.is_empty() {
            if english {
                "Unnamed model"
            } else {
                "未命名模型"
            }
        } else {
            value
        }
    };
    Confirm::with_details(
        if english {
            "Delete route?".into()
        } else {
            "删除路由?".into()
        },
        if english {
            format!(
                "{upstream} on {} will be removed from {model_name}.",
                text(&provider["display_name"])
            )
        } else {
            format!(
                "{} 上的 {upstream} 将从“{model_name}”的分组中移除。",
                text(&provider["display_name"])
            )
        },
        if english {
            "Delete".into()
        } else {
            "删除".into()
        },
        if english {
            "Cancel".into()
        } else {
            "取消".into()
        },
        true,
        "model.delete",
        json!({
            "provider_id":text(&provider["id"]),
            "model_id":text(&model["id"]),
        }),
    )
}

fn route_action_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    native_compact_button(ui, label, 24., enabled, 15.)
}

fn display_number(value: f64) -> String {
    if value.fract() == 0. {
        format!("{value:.0}")
    } else {
        let mut text = value.to_string();
        if text.contains('.') {
            while text.ends_with('0') {
                text.pop();
            }
        }
        text
    }
}

pub(super) fn protocol_label(surface: &str, _english: bool) -> &'static str {
    match surface {
        "openai/responses" => "OpenAI Responses",
        "openai/chat" => "OpenAI Chat Completions",
        "anthropic" => "Anthropic Messages",
        "openai/images" => "OpenAI Images",
        "openai/videos" => "OpenAI Videos",
        _ => "OpenAI Chat Completions",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_labels_match_original_menu_titles() {
        assert_eq!(protocol_label("openai/responses", true), "OpenAI Responses");
        assert_eq!(
            protocol_label("openai/chat", false),
            "OpenAI Chat Completions"
        );
        assert_eq!(protocol_label("anthropic", true), "Anthropic Messages");
        assert_eq!(protocol_label("openai/images", false), "OpenAI Images");
        assert_eq!(protocol_label("openai/videos", true), "OpenAI Videos");
    }

    #[test]
    fn route_placeholder_uses_original_case_folded_numeric_suffix() {
        assert_eq!(unique_route_model_name(&[], "New model"), "New model");
        assert_eq!(
            unique_route_model_name(&["new MODEL".into()], "New model"),
            "New model2"
        );
        assert_eq!(
            unique_route_model_name(
                &["新建模型".into(), "新建模型2".into(), " 新建模型3 ".into()],
                "新建模型"
            ),
            "新建模型4"
        );
    }

    #[test]
    fn route_key_inheritance_matches_slot_then_unambiguous_name() {
        let provider = json!({
            "key_states": [
                {"id": "slot-a", "name": "alpha"},
                {"id": "slot-b", "name": "duplicate"},
                {"id": "slot-c", "name": "duplicate"},
                {"id": "slot-d", "api_key_name": "fallback"}
            ]
        });
        assert_eq!(
            route_model_key_state(
                &json!({"provider_key_id":"slot-b","api_key_name":"alpha"}),
                &provider
            ),
            Some(("slot-b".into(), "duplicate".into()))
        );
        assert_eq!(
            route_model_key_state(&json!({"api_key_name":"alpha"}), &provider),
            Some(("slot-a".into(), "alpha".into()))
        );
        assert_eq!(
            route_model_key_state(&json!({"api_key_name":"duplicate"}), &provider),
            None
        );
        let states = provider["key_states"].as_array().unwrap();
        assert_eq!(
            selected_route_key_state(states, "custom:slot-b"),
            Some(("slot-b".into(), "duplicate".into()))
        );
        assert_eq!(
            route_provider_key_state(&provider["key_states"][3]),
            Some(("slot-d".into(), "fallback".into()))
        );
    }

    #[test]
    fn added_route_id_reads_core_reply_shapes_and_ignores_empty_ids() {
        assert_eq!(
            added_route_id(&json!({"action_summary":{"added_rows":[{"id":"route-1"}]}})),
            Some("route-1".into())
        );
        assert_eq!(
            added_route_id(&json!({"result":{"action_summary":{"added_rows":[{"id":"route-2"}]}}})),
            Some("route-2".into())
        );
        assert_eq!(
            added_route_id(&json!({"action_summary":{"added_rows":[{"id":""}]}})),
            None
        );
    }

    #[test]
    fn route_speed_matches_latest_original_and_rejects_buffered_bursts() {
        assert_eq!(
            route_speed(&json!({
                "status": "ok",
                "output_token_count_per_second": 12.5,
                "first_token_seconds": 0.25
            })),
            Some(12.5)
        );
        assert_eq!(
            route_speed(&json!({
                "status": "ok",
                "first_token_seconds": 0.25,
                "seconds": 0.0
            })),
            None
        );
        assert_eq!(
            route_speed(&json!({
                "status": "error",
                "output_token_count_per_second": 12.5,
                "first_token_seconds": 0.25
            })),
            None
        );
        assert_eq!(
            route_speed(&json!({
                "status": "ok",
                "output_token_count_per_second": 12.5,
                "first_token_seconds": -0.1
            })),
            None
        );
    }

    #[test]
    fn public_speed_text_matches_success_failure_probe_and_burst_copy() {
        let success = json!({
            "order_mode": "relay_multiplier",
            "order": 2.4,
            "probe": {
                "ok": true,
                "speed_test": {
                    "status": "ok",
                    "output_token_count_per_second": 42.34,
                    "first_token_seconds": 0.456
                }
            }
        });
        let zh = public_speed_text(&success, false, false, None);
        assert_eq!(zh.status, "42.3 tok/s");
        assert_eq!(zh.meta, "×2.4 · 首输出 456 ms");
        assert!(!zh.failed);
        let en = public_speed_text(&success, true, false, None);
        assert_eq!(en.meta, "×2.4 · First output 456 ms");

        let burst = json!({
            "order_mode": "manual",
            "order": 1,
            "probe": {
                "ok": true,
                "speed_test": {
                    "status": "ok",
                    "first_token_seconds": 0.25
                }
            }
        });
        let unavailable = public_speed_text(&burst, true, false, None);
        assert_eq!(unavailable.status, "Speed unavailable");
        assert_eq!(unavailable.meta, "#1 · First output 250 ms");
        assert!(unavailable.failed);

        let probing = public_speed_text(&success, false, true, None);
        assert_eq!(probing.status, "…");
        assert_eq!(probing.meta, "×2.4");
        assert!(!probing.failed);

        let live_failure = public_speed_text(
            &success,
            false,
            false,
            Some(LiveSpeed::Failed { first: None }),
        );
        assert_eq!(live_failure.status, "测速不可用");
        assert_eq!(live_failure.meta, "×2.4");
        assert!(live_failure.failed);
        let live_partial = public_speed_text(
            &success,
            false,
            false,
            Some(LiveSpeed::Failed { first: Some(0.75) }),
        );
        assert_eq!(live_partial.meta, "×2.4 · 首输出 750 ms");
        let live_success = public_speed_text(
            &burst,
            false,
            false,
            Some(LiveSpeed::Success {
                rate: 19.34,
                first: 0.5,
            }),
        );
        assert_eq!(live_success.status, "19.3 tok/s");
        assert_eq!(live_success.meta, "#1 · 首输出 500 ms");
        assert!(!live_success.failed);
    }

    #[test]
    fn public_context_tokens_and_labels_match_original_formatting() {
        assert_eq!(public_tokens_text(Some(1_000_000), true), "1,000,000");
        assert_eq!(public_tokens_text(Some(0), true), "Not available");
        assert_eq!(public_tokens_text(Some(0), false), "不可用");
        assert_eq!(public_tokens_text(None, true), "None");
        assert_eq!(public_tokens_text(None, false), "无");

        let contexts = json!({
            "gpt-5": {"context_window": 1_050_000, "recommended_context_window": 400_000.0},
            "video": {"context_window": 0}
        });
        let record = public_context_record(&contexts, " gpt-5 ").unwrap();
        assert_eq!(
            public_context_tokens(record, "context_window"),
            Some(1_050_000)
        );
        assert_eq!(
            public_context_tokens(record, "recommended_context_window"),
            Some(400_000)
        );
        assert_eq!(
            public_context_tokens(
                public_context_record(&contexts, "video").unwrap(),
                "context_window"
            ),
            Some(0)
        );
        assert!(public_context_record(&contexts, "missing").is_none());
        assert_eq!(
            public_context_tokens(&json!({"context_window": -1}), "context_window"),
            None
        );
    }

    #[test]
    fn route_detail_uses_display_upstream_and_joins_credential() {
        assert_eq!(
            public_route_detail("openai/gpt-5", "Team key", "gpt-5"),
            "openai/gpt-5 · Team key"
        );
        assert_eq!(
            public_route_detail("gpt-5", "Team key", "gpt-5"),
            "Team key"
        );
        assert_eq!(
            public_route_detail("vendor/model", "", "alias"),
            "vendor/model"
        );
        assert_eq!(display_upstream_model(" openai/gpt-5 "), "gpt-5");
        assert_eq!(display_upstream_model("anthropic/claude-5"), "claude-5");
        assert_eq!(display_upstream_model("vendor/model"), "vendor/model");
        assert_eq!(
            upstream_model_label(&json!({"litellm_model":"chatgpt/gpt-5"})),
            "gpt-5"
        );
    }

    #[test]
    fn middle_ellipsis_keeps_both_ends_within_width() {
        let measure = |value: &str| value.chars().count() as f32;
        assert_eq!(middle_ellipsis("abcdefghij", 10., measure), "abcdefghij");
        assert_eq!(middle_ellipsis("abcdefghij", 7., measure), "abc…hij");
        assert_eq!(middle_ellipsis("abcdefghij", 2., measure), "a…");
        assert_eq!(
            middle_ellipsis("甲乙丙丁戊己庚辛", 5., measure),
            "甲乙…庚辛"
        );
        assert_eq!(middle_ellipsis("abc", 0., measure), "");
    }

    #[test]
    fn route_reorder_moves_one_id_and_preserves_other_rows() {
        let rows = [
            (json!({}), json!({"id":"a"})),
            (json!({}), json!({"id":"b"})),
            (json!({}), json!({"id":"c"})),
            (json!({}), json!({"id":"d"})),
        ];
        let routes = rows.each_ref().map(|(provider, model)| (provider, model));
        assert_eq!(
            reorder_route_ids(&routes, &[0, 1, 2, 3], 3, 1),
            Some((
                vec!["a".into(), "d".into(), "b".into(), "c".into()],
                "d".into()
            ))
        );
        assert_eq!(
            reorder_route_ids(&routes, &[0, 1, 2, 3], 0, 3),
            Some((
                vec!["b".into(), "c".into(), "d".into(), "a".into()],
                "a".into()
            ))
        );
        assert!(reorder_route_ids(&routes, &[0, 1, 2, 3], 1, 1).is_none());
        assert!(reorder_route_ids(&routes, &[0, 1], 0, 2).is_none());
    }

    #[test]
    fn public_edit_state_preserves_dirty_drafts_and_clears_rename_on_target_change() {
        let mut state = PublicEditState::default();
        state.sync("Alpha", Some(128_000));
        assert_eq!(state.name, "Alpha");
        assert_eq!(state.context, "128000");

        state.name = "Beta".into();
        state.context = "64000".into();
        state.sync("Alpha", Some(128_000));
        assert_eq!(state.name, "Beta");
        assert_eq!(state.context, "64000");

        state.pending_public_name = "Beta".into();
        state.drag = Some(RouteDrag {
            from: 0,
            to: 1,
            origin_y: 20.,
        });
        state.sync("Beta", None);
        assert_eq!(state.name, "Beta");
        assert_eq!(state.name_base, "Beta");
        assert!(state.context.is_empty());
        assert!(state.pending_public_name.is_empty());
        assert!(state.drag.is_none());
    }
}
