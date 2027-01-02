use crate::Api;
use crate::SemiboldText;
use crate::kit::{self, TABLE_HEADER_HEIGHT, TABLE_ROW_HEIGHT};
use crate::record_child_viewport;
use crate::theme::ThemeTokens;
use eframe::egui::{self, RichText};
use serde_json::{Value, json};
use std::{collections::HashMap, hash::Hash};

// Row indices are stable only within one immutable log snapshot.
struct LogCellComputer(std::sync::Arc<Value>);

impl egui::cache::ComputerMut<(usize, &'static str, bool), String> for LogCellComputer {
    fn compute(&mut self, (index, field, en): (usize, &'static str, bool)) -> String {
        log_cell(&self.0["records"][index], field, en)
    }
}

type GroupedTrace = (bool, std::sync::Arc<Vec<RouteTraceRequest>>);

struct CachedLog {
    revision: u64,
    log: std::sync::Arc<Value>,
    grouped: Option<GroupedTrace>,
}

/// Both log explorers have a short index and a scrollable detail pane. Keep
/// both on screen when possible; in landscape let the whole pair scroll too.
fn log_workspace(
    ui: &mut egui::Ui,
    id: &str,
    contents: impl FnOnce(&mut egui::Ui, kit::WorkspaceLayout),
) {
    let stacked = ui.available_width() < kit::WorkspaceLayout::SPLIT_WIDTH;
    let min_height = if stacked { 158. + 6. + 350. } else { 320. };
    let height = ui.available_height().max(min_height);
    let draw = |ui: &mut egui::Ui| {
        let width = ui.available_width();
        let list_height = (height * 0.3).clamp(158., 224.);
        let list_width = (width * 0.31).clamp(252., 360.);
        let panes = if stacked {
            kit::WorkspaceLayout {
                list: egui::vec2(width, list_height),
                inspector: egui::vec2(width, height - list_height - 6.),
                stacked,
            }
        } else {
            kit::WorkspaceLayout {
                list: egui::vec2(list_width, height),
                inspector: egui::vec2(width - list_width - 6., height),
                stacked,
            }
        };
        ui.allocate_ui_with_layout(egui::vec2(width, height), panes.layout(), |ui| {
            ui.spacing_mut().item_spacing = egui::Vec2::splat(6.);
            contents(ui, panes);
        });
    };
    if ui.available_height() < min_height {
        crate::scroll::PersistentVertical::new()
            .id_salt(("short-log-workspace", id))
            .auto_shrink([false, false])
            .show(ui, draw);
    } else {
        draw(ui);
    }
}

#[derive(Default)]
pub(crate) struct Settings {
    original: Value,
    draft: Value,
    pending: Option<(u64, bool)>,
    tab: usize,
    filter: String,
    log: Option<std::sync::Arc<Value>>,
    log_cells: Option<egui::cache::FrameCache<String, LogCellComputer>>,
    log_revision: Option<u64>,
    cached_logs: HashMap<&'static str, CachedLog>,
    logs_id: Option<u64>,
    logs_request_tab: Option<&'static str>,
    logs_control_pending: Option<(u64, &'static str)>,
    log_error: Option<String>,
    log_selected: Option<usize>,
    route_trace_scroll: RouteTraceScrollState,
    log_run_selected: Option<usize>,
    log_detail: Option<Value>,
    /// Bumped whenever `log_detail` gets a new record, so the pretty-printed
    /// text below is rebuilt once per record instead of once per frame.
    log_detail_serial: u64,
    log_detail_text: Option<((u64, u8, bool), std::sync::Arc<str>)>,
    log_detail_open: bool,
    log_detail_mode: u8,
    /// The log table whose detail column opened this record. Its summary is
    /// repeated at the top of the record so the reason stays readable without
    /// finding the corresponding fields at the end of a long JSON object.
    log_detail_tab: Option<&'static str>,
    log_filter_changed_at: Option<f64>,
    log_filter_queued: bool,
    log_last_poll: Option<f64>,
    /// When an older page of requests may be asked for again after a load
    /// that failed.
    logs_older_retry_at: Option<f64>,
    online_usage_source: String,
    online_usage_pending_source: Option<String>,
    online_usage_pending_action: Option<&'static str>,
    online_usage_range: String,
    online_usage_page_draft: String,
    online_usage_page_loaded: u64,
    online_usage_range_prompt: bool,
    online_usage_range_draft: String,
    online_usage_range_saved: String,
    online_usage_range_error: Option<String>,
    log_clear_confirm: bool,
    /// Widths the reader dragged out for a log column, keyed by tab and field.
    /// A user-resized column keeps its width across polls, as the original
    /// AppKit table's user-resized columns do.
    log_column_widths: HashMap<(&'static str, &'static str), f32>,
    log_layout_signature: Option<(&'static str, bool, u32)>,
    log_layout_columns: Vec<(&'static str, f32, &'static str)>,
    service_preferences_pending: Vec<(u64, bool)>,
    hide_window_requested: bool,
    service_action_pending: Option<(u64, &'static str)>,
    service_reclaim_confirm: bool,
    runtime_values: Value,
    runtime_original: Value,
    runtime_category: String,
    runtime_pending: Vec<u64>,
    runtime_secrets: HashMap<String, SecretField>,
    runtime_dsh_sync_token: String,
    general_master_key: SecretField,
    general_web_key: SecretField,
    general_port: String,
    general_port_original: String,
    general_port_dirty: bool,
    general_port_pending: Option<u64>,
    general_port_error: Option<String>,
    webdav_open: bool,
    webdav_sync_pending: Option<(u64, &'static str)>,
    webdav_compare_pending: Option<(u64, String)>,
    webdav_conflict_open: bool,
    webdav_show_contents: bool,
    webdav_conflict_document: String,
    webdav_conflict_pair: Option<Value>,
    webdav_password: SecretField,
    webdav_secret_staged: bool,
    webdav_error: Option<String>,
    webdav_status: Option<String>,
    webdav_refresh_at: f64,
}

const ROUTE_TRACE_SCROLL_IDLE_SECONDS: f64 = 0.15;
/// How close to the end of the request list, in points, older rows start
/// loading: four rows.
const LOGS_LOAD_OLDER_MARGIN: f32 = 88.;
/// How long an automatic load of older requests waits after one failed.
const LOGS_LOAD_OLDER_RETRY_SECONDS: f64 = 5.;

#[derive(Default)]
struct RouteTraceScrollState {
    visible: std::sync::Arc<Vec<RouteTraceRequest>>,
    grouped: Option<GroupedTrace>,
    #[cfg(not(target_arch = "wasm32"))]
    pending: Option<(bool, std::sync::mpsc::Receiver<Vec<RouteTraceRequest>>)>,
    scrolling: bool,
    idle_at: Option<f64>,
    sidebar_offset: egui::Vec2,
    timeline_offset: egui::Vec2,
}

impl RouteTraceScrollState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn grouped_requests(
        &mut self,
        log: &std::sync::Arc<Value>,
        en: bool,
        ctx: &egui::Context,
    ) -> Result<Option<std::sync::Arc<Vec<RouteTraceRequest>>>, &'static str> {
        if let Some((english, requests)) = &self.grouped
            && *english == en
        {
            return Ok(Some(requests.clone()));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let requests = {
            if self
                .pending
                .as_ref()
                .is_none_or(|(english, _)| *english != en)
            {
                let (tx, rx) = std::sync::mpsc::channel();
                self.pending = Some((en, rx));
                let log = log.clone();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    if tx.send(route_trace_requests(&log, en)).is_ok() {
                        ctx.request_repaint();
                    }
                });
                return Ok(None);
            }
            let (_, rx) = self.pending.as_ref().expect("pending trace grouping");
            match rx.try_recv() {
                Ok(rows) => {
                    self.pending = None;
                    std::sync::Arc::new(rows)
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(if en {
                        "Route trace grouping failed"
                    } else {
                        "路由跟踪分组失败"
                    });
                }
            }
        };
        #[cfg(target_arch = "wasm32")]
        let requests = std::sync::Arc::new(route_trace_requests(log, en));
        self.grouped = Some((en, requests.clone()));
        Ok(Some(requests))
    }

    // Keep the visible requests fixed until both scrollers have settled.
    fn requests_for_frame(
        &mut self,
        requests: std::sync::Arc<Vec<RouteTraceRequest>>,
        now: f64,
    ) -> std::sync::Arc<Vec<RouteTraceRequest>> {
        if self.idle_at.is_some_and(|deadline| now >= deadline) {
            self.scrolling = false;
            self.idle_at = None;
        }
        if !self.scrolling {
            self.visible = requests;
        }
        self.visible.clone()
    }

    fn observe_sidebar_scroll(&mut self, offset: egui::Vec2, now: f64) -> bool {
        let moved = (offset - self.sidebar_offset).length_sq() > 0.01;
        self.sidebar_offset = offset;
        if moved {
            self.scrolling = true;
            self.idle_at = Some(now + ROUTE_TRACE_SCROLL_IDLE_SECONDS);
        }
        moved
    }

    fn observe_timeline_scroll(&mut self, offset: egui::Vec2, now: f64) -> bool {
        let moved = (offset - self.timeline_offset).length_sq() > 0.01;
        self.timeline_offset = offset;
        if moved {
            self.scrolling = true;
            self.idle_at = Some(now + ROUTE_TRACE_SCROLL_IDLE_SECONDS);
        }
        moved
    }
}

#[derive(Clone)]
enum SecretStep {
    ReadCapability,
    ReadValue,
    WriteCapability {
        value: String,
        clear: bool,
        path: &'static str,
    },
    WriteValue,
}

#[derive(Default)]
pub(crate) struct SecretField {
    pub(crate) value: String,
    baseline: String,
    present: bool,
    loaded: bool,
    pending: Option<(u64, SecretStep)>,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecretOutcome {
    Loaded,
    Written,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecisionResult {
    Open,
    Cancel,
    Confirm,
}

/// AppKit
/// `presentDecisionPanel` and Windows `RunOwnedModalWindow` both draw each
/// confirmation as a borderless child window, not as a floating window inside
/// the settings viewport. Keep the embedded-window branch for browsers, where
/// eframe has no secondary viewport to host it.
pub(crate) fn show_decision_viewport(
    ctx: &egui::Context,
    viewport_name: &'static str,
    window_id: egui::Id,
    title: &str,
    size: egui::Vec2,
    mut contents: impl FnMut(&mut egui::Ui, bool) -> DecisionResult,
) -> DecisionResult {
    let mut result = DecisionResult::Open;
    if ctx.embed_viewports() {
        let (answer, closed) =
            crate::providers::viewport::web_dialog(ctx, window_id, title, size, |ui| {
                contents(ui, false)
            });
        return if closed && answer == DecisionResult::Open {
            DecisionResult::Cancel
        } else {
            answer
        };
    }
    let viewport_id = egui::ViewportId::from_hash_of(("decision-viewport", viewport_name));
    let builder = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(size)
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_movable_by_background(true)
        .with_has_shadow(true);
    ctx.show_viewport_immediate(viewport_id, builder, |ctx, _| {
        record_child_viewport(ctx, viewport_id);
        let tokens = ctx.tokens();
        let native_close = ctx.input(|input| {
            input.viewport().close_requested() || input.key_pressed(egui::Key::Escape)
        });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(tokens.card)
                    .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                    .corner_radius(11.)
                    .inner_margin(egui::Margin::same(20)),
            )
            .show_inside(ctx, |ui| {
                ui.spacing_mut().item_spacing = egui::Vec2::new(6., 0.);
                let answer = contents(ui, true);
                if answer != DecisionResult::Open {
                    result = answer;
                }
            });
        if native_close && result == DecisionResult::Open {
            result = DecisionResult::Cancel;
        }
    });
    result
}

pub(crate) fn decision_buttons(
    ui: &mut egui::Ui,
    cancel: &str,
    confirm: &str,
    kind: kit::DecisionKind,
) -> DecisionResult {
    let spacing = 8.;
    let width = ((ui.available_width() - spacing) * 0.5).max(68.);
    // A focused cancel, tool, field or popup owns Enter before any default.
    // Destructive decisions require an explicit click or focused button press.
    let default_pressed = kind == kit::DecisionKind::Primary && kit::default_enter(ui);
    let mut result = DecisionResult::Open;
    ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            if kit::Button::secondary(cancel).answer(ui, width).clicked() {
                result = DecisionResult::Cancel;
            }
            let confirm = match kind {
                kit::DecisionKind::Primary => kit::Button::primary(confirm),
                kit::DecisionKind::Destructive => kit::Button::destructive(confirm),
            };
            if confirm.answer(ui, width).clicked() {
                result = DecisionResult::Confirm;
            }
        });
    });
    if result == DecisionResult::Open && default_pressed {
        result = DecisionResult::Confirm;
    }
    result
}

impl SecretField {
    pub(crate) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn load(&mut self, api: &mut Api, domain: &str, field: &str, target: &str) {
        if self.loaded || self.pending.is_some() || self.error.is_some() {
            return;
        }
        let mut payload = json!({"domain":domain,"field":field});
        if !target.is_empty() {
            payload["target"] = target.into();
        }
        self.pending = Some((
            api.host("/host/secret/read-capability", payload),
            SecretStep::ReadCapability,
        ));
    }

    pub(crate) fn stage(
        &mut self,
        api: &mut Api,
        domain: &str,
        field: &str,
        target: &str,
        clear: bool,
    ) {
        self.write(api, domain, field, target, clear, "/host/secret/stage");
    }

    pub(crate) fn save_provider_key(&mut self, api: &mut Api, target: &str) {
        self.write(
            api,
            "providers_models",
            "api_key",
            target,
            self.value.trim().is_empty(),
            "/host/secret/save",
        );
    }

    fn write(
        &mut self,
        api: &mut Api,
        domain: &str,
        field: &str,
        target: &str,
        clear: bool,
        path: &'static str,
    ) {
        if self.pending.is_some() {
            return;
        }
        self.error = None;
        let mut payload = json!({"domain":domain,"field":field,"purpose":"settings"});
        if !target.is_empty() {
            payload["target"] = target.into();
        }
        self.pending = Some((
            api.host("/host/secret/capability", payload),
            SecretStep::WriteCapability {
                value: self.value.trim().to_owned(),
                clear,
                path,
            },
        ));
    }

    pub(crate) fn changed(&self) -> bool {
        self.value.trim() != self.baseline.trim()
    }

    pub(crate) fn has_pending_edit(&self) -> bool {
        self.changed()
            || matches!(
                self.pending,
                Some((
                    _,
                    SecretStep::WriteCapability { .. } | SecretStep::WriteValue
                ))
            )
    }

    pub(crate) fn present(&self) -> bool {
        self.present
    }

    pub(crate) fn loaded(&self) -> bool {
        self.loaded
    }

    pub(crate) fn adopt(&mut self, value: String) {
        if self.loaded {
            return;
        }
        self.present = !value.is_empty();
        self.value = value;
        self.baseline.clone_from(&self.value);
        self.loaded = true;
        self.error = None;
    }

    pub(crate) fn discard_prefilled(&mut self, api: &mut Api) {
        if let Some((id, SecretStep::ReadCapability | SecretStep::ReadValue)) = self.pending {
            api.discard_read(id);
            self.pending = None;
        }
        self.value.clear();
        self.baseline.clear();
        self.present = false;
        self.loaded = true;
        self.error = None;
    }

    pub(crate) fn replace_clean(&mut self, value: String) {
        self.present = !value.is_empty();
        self.value.clone_from(&value);
        self.baseline = value;
        self.loaded = true;
        self.error = None;
    }

    pub(crate) fn poll(&mut self, api: &mut Api) -> Option<SecretOutcome> {
        let Some((id, step)) = self.pending.clone() else {
            return None;
        };
        let Some(result) = api.take(id) else {
            return None;
        };
        self.pending = None;
        match (step, result) {
            (SecretStep::ReadCapability, Ok(value)) => {
                let Some(token) = value["secret_read_token"].as_str() else {
                    self.error = Some(if api.english() {
                        "The service did not issue a secret read lease.".into()
                    } else {
                        "服务没有签发密钥读取租约。".into()
                    });
                    return Some(SecretOutcome::Failed);
                };
                self.pending = Some((
                    api.host("/host/secret/read", json!({"secret_read_token":token})),
                    SecretStep::ReadValue,
                ));
                None
            }
            (SecretStep::ReadCapability, Err(error)) => {
                self.error = Some(error);
                Some(SecretOutcome::Failed)
            }
            (SecretStep::ReadValue, Ok(value)) => {
                self.value = value["value"].as_str().unwrap_or_default().to_owned();
                self.baseline.clone_from(&self.value);
                self.present = !self.value.is_empty();
                self.loaded = true;
                self.error = None;
                Some(SecretOutcome::Loaded)
            }
            (SecretStep::ReadValue, Err(error)) => {
                self.loaded = true;
                self.error = Some(error);
                Some(SecretOutcome::Failed)
            }
            (SecretStep::WriteCapability { value, clear, path }, Ok(capability)) => {
                let Some(token) = capability["secret_token"].as_str() else {
                    self.error = Some(if api.english() {
                        "The service did not issue a secret write lease.".into()
                    } else {
                        "服务没有签发密钥写入租约。".into()
                    });
                    return Some(SecretOutcome::Failed);
                };
                let payload = if clear {
                    json!({"secret_token":token,"clear":true})
                } else {
                    json!({"secret_token":token,"value":value})
                };
                self.pending = Some((api.host(path, payload), SecretStep::WriteValue));
                None
            }
            (SecretStep::WriteCapability { .. }, Err(error)) => {
                self.error = Some(error);
                Some(SecretOutcome::Failed)
            }
            (SecretStep::WriteValue, Ok(value)) => {
                self.present = value["present"] == true;
                if !self.present {
                    self.value.clear();
                }
                self.baseline.clone_from(&self.value);
                self.error = None;
                api.refresh();
                Some(SecretOutcome::Written)
            }
            (SecretStep::WriteValue, Err(error)) => {
                self.error = Some(error);
                Some(SecretOutcome::Failed)
            }
        }
    }

    fn reset(&mut self) {
        self.value.clone_from(&self.baseline);
        self.error = None;
    }
}

impl Settings {
    pub(crate) fn open_logs_tab(&mut self, tab: &str) {
        self.tab = match tab {
            "route-trace" => 1,
            "service" => 2,
            "actions" => 3,
            "recovery" => 4,
            "online-usage" => 5,
            "scheduled-tasks" => 6,
            _ => 0,
        };
        self.log = None;
        self.log_cells = None;
        self.log_layout_signature = None;
        self.log_layout_columns.clear();
        self.log_revision = None;
        self.log_error = None;
        self.filter.clear();
        self.log_filter_queued = false;
        self.log_filter_changed_at = None;
        self.log_selected = None;
        self.route_trace_scroll.reset();
        self.log_run_selected = None;
        self.clear_log_detail();
        self.online_usage_pending_source = None;
        self.online_usage_pending_action = None;
        self.log_last_poll = None;
    }

    pub(crate) fn open_webdav_settings(&mut self) {
        self.webdav_open = true;
    }

    pub fn general(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        if let Some(outcome) = self.general_master_key.poll(api) {
            match outcome {
                SecretOutcome::Loaded => {}
                SecretOutcome::Written => api.notice(if en { "Saved." } else { "已保存。" }),
                SecretOutcome::Failed => {
                    if let Some(error) = self.general_master_key.error.clone() {
                        api.error(error)
                    }
                }
            }
        }
        if let Some(outcome) = self.general_web_key.poll(api) {
            match outcome {
                SecretOutcome::Loaded => {}
                SecretOutcome::Written => api.notice(if en { "Saved." } else { "已保存。" }),
                SecretOutcome::Failed => {
                    if let Some(error) = self.general_web_key.error.clone() {
                        api.error(error)
                    }
                }
            }
        }
        self.general_master_key
            .load(api, "runtime", "setting", "YOUNG_ROUTER_MASTER_KEY");
        self.general_web_key
            .load(api, "runtime", "setting", "YOUNG_ROUTER_WEB_PASSWORD");
        if let Some((id, action)) = self.service_action_pending
            && let Some(result) = api.take(id)
        {
            self.service_action_pending = None;
            match result {
                Ok(_) => {
                    let port = api.snapshot["service"]["port"].as_u64().unwrap_or(12390);
                    let message = if en {
                        match action {
                            "reclaim" => {
                                format!(
                                    "Ended the process on port {port} and restarted the service"
                                )
                            }
                            "restart" => "Service restarted".into(),
                            _ => "Service started".into(),
                        }
                    } else {
                        match action {
                            "reclaim" => {
                                format!("已结束占用端口 {port} 的进程并重启服务")
                            }
                            "restart" => "服务已重启".into(),
                            _ => "服务已启动".into(),
                        }
                    };
                    api.notice(message);
                    api.refresh();
                }
                Err(error) => {
                    api.error(error);
                    api.refresh();
                }
            }
        }
        if let Some(id) = self.general_port_pending
            && let Some(result) = api.take(id)
        {
            self.general_port_pending = None;
            if let Err(error) = result {
                self.general_port_error = Some(error);
                self.general_port_dirty = false;
            }
        }
        let snapshot = api.live_snapshot();
        let port_item = snapshot["domains"]["runtime"]["settings"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| {
                item["id"].as_str().or_else(|| item["key"].as_str()) == Some("LITELLM_PORT")
            })
            .cloned();
        let host_stated = port_item
            .as_ref()
            .is_some_and(|item| item["host_stated"] == true);
        let port_default = port_item
            .as_ref()
            .and_then(|item| item["default"].as_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("12390")
            .to_owned();
        let stored_port = port_item
            .as_ref()
            .and_then(|item| item["value"].as_str())
            .or_else(|| snapshot["domains"]["runtime"]["values"]["LITELLM_PORT"].as_str())
            .unwrap_or("12390")
            .to_owned();
        if !self.general_port_dirty {
            self.general_port.clone_from(&stored_port);
            self.general_port_original.clone_from(&stored_port);
        } else if stored_port == self.general_port {
            self.general_port_original.clone_from(&self.general_port);
            self.general_port_dirty = false;
            self.general_port_error = None;
        }

        let conflict_port = api.snapshot["service"]["port_conflict"]["port"]
            .as_u64()
            .map(|port| port.to_string())
            .unwrap_or_default();
        crate::kit::page_body(ui, |ui| {
            settings_section_title(ui, if en { "Interface" } else { "界面" });
            ui.add_space(4.);
            runtime_row(
                ui,
                false,
                |ui| {
                    settings_row_heading(
                        ui,
                        if en { "Language" } else { "语言" },
                        if en {
                            "The language of the interface and messages."
                        } else {
                            "界面和提示信息使用的语言。"
                        },
                        None,
                        None,
                        en,
                    );
                },
                |ui| crate::language::show(ui, api, en),
            );

            if !api.is_web() {
                settings_section_divider(ui);
                settings_section_title(ui, if en { "Startup" } else { "启动" });
                ui.add_space(4.);
                self.service_preferences(ui, api);
            }

            settings_section_divider(ui);
            settings_section_title(ui, if en { "Service" } else { "服务" });
            ui.add_space(4.);
            let service = api.snapshot["service"].clone();
            let state = service["state"].as_str().unwrap_or("unknown");
            let port = api.snapshot["service"]["port"]
                .as_u64()
                .or_else(|| self.general_port.parse::<u64>().ok())
                .unwrap_or(12390);
            let service_label = match (state, en) {
                ("running", true) => format!("Running (port {port})"),
                ("running", false) => format!("运行中 (端口 {port})"),
                ("starting", true) => "Starting".into(),
                ("starting", false) => "启动中".into(),
                ("unhealthy", true) => "Unhealthy".into(),
                ("unhealthy", false) => "不健康".into(),
                ("stopped", true) => "Stopped".into(),
                ("stopped", false) => "已停止".into(),
                (_, true) => "Unknown".into(),
                (_, false) => "未知".into(),
            };
            let restart = matches!(state, "unhealthy" | "starting");
            let reclaim = !conflict_port.is_empty() && !restart;
            let action_available = state == "stopped" || restart || reclaim;
            let action_title = action_available.then(|| {
                if reclaim {
                    if en {
                        "End the process and restart"
                    } else {
                        "结束占用进程并重启"
                    }
                } else if restart {
                    if en {
                        "Restart service"
                    } else {
                        "重启服务"
                    }
                } else if en {
                    "Start service"
                } else {
                    "启动服务"
                }
            });
            runtime_row(
                ui,
                false,
                |ui| {
                    settings_row_heading(
                        ui,
                        if en { "Proxy service" } else { "代理服务" },
                        if en {
                            "The local gateway that forwards requests to your providers."
                        } else {
                            "把请求转发给各供应商的本地网关。"
                        },
                        None,
                        None,
                        en,
                    );
                },
                |ui| {
                    ui.add(egui::Label::new(service_label.as_str()).truncate());
                    if let Some(title) = action_title {
                        let service_busy = self.service_action_pending.is_some();
                        let enabled =
                            kit::busy_action_enabled(service_busy, api.busy || api.committing);
                        let button = if restart || reclaim {
                            kit::Button::secondary(title)
                        } else {
                            kit::Button::primary(title)
                        };
                        if button
                            .enabled(enabled)
                            .busy(service_busy)
                            .show(ui)
                            .clicked()
                            && !service_busy
                        {
                            if reclaim {
                                self.service_reclaim_confirm = true;
                            } else {
                                let operation = if restart {
                                    "service.restart"
                                } else {
                                    "service.start"
                                };
                                self.service_action_pending = Some((
                                    api.service(operation, json!({})),
                                    if restart { "restart" } else { "start" },
                                ));
                            }
                        }
                    }
                },
            );
            let failure_detail = service["detail"].as_str().unwrap_or_default();
            if state != "running" && conflict_port.is_empty() && !failure_detail.is_empty() {
                let reason = if let Some(code) = failure_detail.strip_prefix("exit ") {
                    if en {
                        format!("exit code {code}")
                    } else {
                        format!("退出码 {code}")
                    }
                } else if failure_detail == "timeout" {
                    if en {
                        "health check timed out".to_owned()
                    } else {
                        "健康检查超时".to_owned()
                    }
                } else {
                    failure_detail.to_owned()
                };
                runtime_row_error(
                    ui,
                    &if en {
                        format!("Last service start failed: {reason}. See server.log for details.")
                    } else {
                        format!("服务上次启动失败：{reason}。详情请查看 server.log。")
                    },
                );
            }
            settings_row_divider(ui);
            runtime_row(
                ui,
                false,
                |ui| {
                    settings_row_heading(
                        ui,
                        if en { "Local port" } else { "本地端口" },
                        if en {
                            "The local port the proxy service listens on."
                        } else {
                            "代理服务监听的本地端口。"
                        },
                        None,
                        Some(port_default.clone()),
                        en,
                    );
                },
                |ui| {
                    let response = crate::kit::text_field(
                        ui,
                        "general-port",
                        &mut self.general_port,
                        96.,
                        !host_stated,
                        "",
                        self.general_port_error.is_some(),
                        false,
                    );
                    self.general_port_dirty |= response.changed();
                    let submitted = response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    if self.general_port_dirty
                        && (response.lost_focus() || submitted)
                        && self.general_port_pending.is_none()
                    {
                        let trimmed = self.general_port.trim();
                        match trimmed.parse::<u16>().ok().filter(|port| *port > 0) {
                            Some(port) if trimmed != self.general_port_original => {
                                self.general_port_error = None;
                                self.general_port = port.to_string();
                                self.general_port_pending = Some(
                                    api.save_runtime_setting("LITELLM_PORT", &self.general_port),
                                );
                            }
                            Some(_) => {
                                self.general_port_dirty = false;
                                self.general_port_error = None;
                            }
                            None => {
                                self.general_port_error = Some(if en {
                                    "Enter a value between 1 and 65535".into()
                                } else {
                                    "请输入 1 - 65535 之间的值".into()
                                });
                            }
                        }
                    }
                },
            );
            if let Some(error) = &self.general_port_error {
                runtime_row_error(ui, error);
            }
            let port_notice = if !conflict_port.is_empty() {
                Some(if en {
                    format!("Port {conflict_port} is occupied.")
                } else {
                    format!("端口 {conflict_port} 已被占用。")
                })
            } else if host_stated {
                Some(if en {
                    "Change the port in the host service configuration.".to_owned()
                } else {
                    "请在主机服务配置中修改端口。".to_owned()
                })
            } else {
                None
            };
            if let Some(notice) = port_notice {
                ui.add_space(6.);
                shadcn_egui::components::label::description(ui, &notice);
            }
            settings_row_divider(ui);
            runtime_row(
                ui,
                false,
                |ui| {
                    settings_row_heading(
                        ui,
                        if en { "API key" } else { "API 密钥" },
                        if en {
                            "The key clients present when calling the proxy."
                        } else {
                            "客户端调用代理时出示的密钥。"
                        },
                        None,
                        None,
                        en,
                    );
                },
                |ui| {
                    let enabled = self.general_master_key.loaded()
                        && !self.general_master_key.busy()
                        && !api.committing;
                    let response = secret_text_field(
                        ui,
                        "general-master-key",
                        &mut self.general_master_key.value,
                        220.,
                        enabled,
                        "",
                    );
                    if self.general_master_key.changed()
                        && (response.lost_focus()
                            || response.has_focus()
                                && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        if self.general_master_key.value.trim().is_empty() {
                            api.error(if en {
                                "Fill in the required fields to continue."
                            } else {
                                "请填写必填项后继续。"
                            });
                        } else {
                            self.general_master_key.stage(
                                api,
                                "runtime",
                                "setting",
                                "YOUNG_ROUTER_MASTER_KEY",
                                false,
                            );
                        }
                    }
                },
            );
            if let Some(error) = &self.general_master_key.error {
                runtime_row_error(ui, error);
            }

            settings_section_divider(ui);
            settings_section_title(ui, if en { "Web page" } else { "网页" });
            ui.add_space(4.);
            runtime_row(
                ui,
                false,
                |ui| {
                    settings_row_heading(
                        ui,
                        if en {
                            "Web admin key"
                        } else {
                            "网页管理密钥"
                        },
                        if en {
                            "The key asked for when opening the web admin page."
                        } else {
                            "打开网页管理界面时需要的密钥。"
                        },
                        None,
                        None,
                        en,
                    );
                },
                |ui| {
                    let enabled = self.general_web_key.loaded()
                        && !self.general_web_key.busy()
                        && !api.committing;
                    let response = secret_text_field(
                        ui,
                        "general-web-key",
                        &mut self.general_web_key.value,
                        220.,
                        enabled,
                        "",
                    );
                    if self.general_web_key.changed()
                        && (response.lost_focus()
                            || response.has_focus()
                                && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        if self.general_web_key.value.trim().is_empty() {
                            api.error(if en {
                                "Fill in the required fields to continue."
                            } else {
                                "请填写必填项后继续。"
                            });
                        } else {
                            self.general_web_key.stage(
                                api,
                                "runtime",
                                "setting",
                                "YOUNG_ROUTER_WEB_PASSWORD",
                                false,
                            );
                        }
                    }
                },
            );
            if let Some(error) = &self.general_web_key.error {
                runtime_row_error(ui, error);
            }
            settings_row_divider(ui);
            runtime_row(
                ui,
                false,
                |ui| {
                    settings_row_heading(
                        ui,
                        if en { "Address" } else { "地址" },
                        if en {
                            "Where the web admin page is served."
                        } else {
                            "网页管理界面的访问地址。"
                        },
                        None,
                        None,
                        en,
                    );
                },
                |ui| {
                    #[cfg(target_arch = "wasm32")]
                    if let Some(location) = web_sys::window().map(|window| window.location())
                        && let (Ok(origin), Ok(path)) = (location.origin(), location.pathname())
                    {
                        ui.hyperlink(format!("{origin}{path}"));
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    if general_web_address_link(ui, &api.web_address()).clicked() {
                        api.open_web_page();
                    }
                },
            );
        });
        if self.service_reclaim_confirm {
            let port = conflict_port.clone();
            let title = if en {
                format!("Port {port} is occupied")
            } else {
                format!("端口 {port} 被占用")
            };
            let message = if en {
                format!(
                    "Mothaw serves on port {port}, so it cannot start while another program holds it. This ends the process listening there and starts the service on that same port. Unsaved work in that program is lost."
                )
            } else {
                "模畅固定在这个端口上提供服务，其他程序占着它时无法启动。这会结束正在监听该端口的进程，并在同一端口启动服务；那个程序里未保存的内容会丢失。".to_owned()
            };
            let result = show_decision_viewport(
                ui.ctx(),
                "service-reclaim-confirm",
                egui::Id::new("service-reclaim-confirm"),
                &title,
                egui::Vec2::new(420., if en { 170. } else { 154. }),
                |ui, native| {
                    if native {
                        ui.add(
                            egui::Label::new(RichText::new(&title).size(13.).semibold()).truncate(),
                        );
                        ui.add_space(11.);
                    }
                    ui.add(egui::Label::new(RichText::new(&message).size(13.)).wrap());
                    ui.add_space(11.);
                    decision_buttons(
                        ui,
                        if en { "Cancel" } else { "取消" },
                        if en {
                            "End the process and restart"
                        } else {
                            "结束占用进程并重启"
                        },
                        kit::DecisionKind::Destructive,
                    )
                },
            );
            match result {
                DecisionResult::Confirm => {
                    self.service_reclaim_confirm = false;
                    self.service_action_pending =
                        Some((api.service("service.reclaim_port", json!({})), "reclaim"));
                }
                DecisionResult::Cancel => self.service_reclaim_confirm = false,
                DecisionResult::Open => {}
            }
        }
    }

    pub fn service_preferences(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        let service = api.live_snapshot()["service"].clone();
        self.service_preferences_pending
            .retain(|&(id, hide)| match api.take(id) {
                None => true,
                Some(result) => {
                    if result.is_ok() && hide && service["launch_background_state"] == "enabled" {
                        self.hide_window_requested = true;
                    }
                    false
                }
            });
        let rows = [
            (
                "autostart",
                service["auto_start_state"] == "enabled",
                if en {
                    "Launch at login"
                } else {
                    "开机自启动"
                },
                if en {
                    "Start Mothaw when you log in."
                } else {
                    "登录系统时自动启动模畅。"
                },
            ),
            (
                "background",
                service["launch_background_state"] == "enabled",
                if en {
                    "Run in background at startup"
                } else {
                    "启动后在后台运行"
                },
                if en {
                    "Keep running in the menu bar after launch instead of opening the window."
                } else {
                    "启动后留在菜单栏运行，不打开主窗口。"
                },
            ),
        ];
        {
            let mut first = true;
            for (kind, current, title, help) in rows {
                if !first {
                    settings_row_divider(ui);
                }
                first = false;
                let mut next = current;
                let interactive = kind == "background" || !api.is_web();
                let note = (kind == "autostart" && api.is_web()).then_some(if en {
                    "Only the desktop app can register a login item, so this switch is off here."
                } else {
                    "开机自启动只能由桌面应用登记，此页面不提供。"
                });
                runtime_row(
                    ui,
                    false,
                    |ui| settings_row_heading(ui, title, help, note, None, en),
                    |ui| {
                        let changed = ui
                            .push_id(("service-preference", kind), |ui| {
                                ui.add_enabled_ui(interactive, |ui| switch(ui, &mut next))
                            })
                            .inner
                            .inner
                            .changed();
                        if changed {
                            let operation = match (kind, next) {
                                ("autostart", true) => "service.autostart_enable",
                                ("autostart", false) => "service.autostart_disable",
                                ("background", true) => "service.launch_background_enable",
                                ("background", false) => "service.launch_background_disable",
                                _ => unreachable!(),
                            };
                            let field = if kind == "background" {
                                "launch_background_state"
                            } else {
                                "auto_start_state"
                            };
                            let id = api.save_service_preference(
                                operation,
                                field,
                                json!(if next { "enabled" } else { "disabled" }),
                            );
                            self.service_preferences_pending
                                .push((id, kind == "background" && next));
                        }
                    },
                );
            }
            if !api.is_web() {
                settings_row_divider(ui);
                let mut updates = service["auto_update_enabled"] == true;
                runtime_row(
                    ui,
                    false,
                    |ui| {
                        settings_row_heading(
                            ui,
                            if en {
                                "Automatic updates"
                            } else {
                                "自动更新"
                            },
                            if en {
                                "Download and install new versions automatically."
                            } else {
                                "有新版本时自动下载并安装。"
                            },
                            None,
                            None,
                            en,
                        );
                    },
                    |ui| {
                        if switch(ui, &mut updates).changed() {
                            let operation = if updates {
                                "service.auto_update_enable"
                            } else {
                                "service.auto_update_disable"
                            };
                            let id = api.save_service_preference(
                                operation,
                                "auto_update_enabled",
                                json!(updates),
                            );
                            self.service_preferences_pending.push((id, false));
                        }
                    },
                );
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn take_hide_window_request(&mut self) -> bool {
        std::mem::take(&mut self.hide_window_requested)
    }

    pub fn changed(&self) -> bool {
        self.original != self.draft
    }
    pub fn reset(&mut self) {
        self.original = Value::Null;
        self.draft = Value::Null;
    }

    pub fn runtime(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        self.runtime_pending.retain(|id| api.take(*id).is_none());
        let secret_keys: Vec<String> = self.runtime_secrets.keys().cloned().collect();
        for key in secret_keys {
            if let Some(field) = self.runtime_secrets.get_mut(&key) {
                if let Some(SecretOutcome::Written) = field.poll(api) {
                    if key == DSH_VISION_ROUTER_CONFIG_KEY && field.value.is_empty() {
                        let fallback = api.snapshot["domains"]["runtime"]["settings"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|item| txt(item, "key") == DSH_VISION_ROUTER_CONFIG_KEY)
                            .map(runtime_default)
                            .unwrap_or_default()
                            .to_owned();
                        field.replace_clean(fallback);
                    }
                    api.notice(if en { "Saved." } else { "已保存。" });
                }
            }
        }
        let snapshot = api.live_snapshot();
        let runtime = &snapshot["domains"]["runtime"];
        if self.runtime_original != runtime["values"] {
            let mut values = runtime["values"].clone();
            if let (Some(current), Some(next)) =
                (self.runtime_values.as_object(), values.as_object_mut())
            {
                for (key, value) in current {
                    if value != &self.runtime_original[key] && next.contains_key(key) {
                        next.insert(key.clone(), value.clone());
                    }
                }
            }
            self.runtime_values = values;
            self.runtime_original = runtime["values"].clone();
        }
        let Some(settings) = runtime["settings"].as_array() else {
            ui.weak(if en {
                "No runtime settings."
            } else {
                "暂无运行设置。"
            });
            return;
        };
        let items: Vec<&Value> = settings
            .iter()
            .filter(|item| item["hidden"] != true)
            .collect();
        let dsh_sync_token = DSH_VISION_ROUTER_QUICK_KEYS
            .iter()
            .map(|key| {
                let value = items
                    .iter()
                    .find(|item| txt(item, "key") == *key)
                    .map(|item| txt(item, "value"))
                    .unwrap_or_default();
                format!("{key}:{value}")
            })
            .collect::<Vec<_>>()
            .join("|");
        if self.runtime_dsh_sync_token != dsh_sync_token {
            self.runtime_dsh_sync_token = dsh_sync_token;
            self.runtime_secrets.remove(DSH_VISION_ROUTER_CONFIG_KEY);
        }
        let mut categories: Vec<(String, String)> = Vec::new();
        for item in &items {
            let category = txt(item, "category");
            if !categories.iter().any(|(id, _)| id == category) {
                categories.push((
                    category.to_owned(),
                    localized(item, en, "category", "category_zh").to_owned(),
                ));
            }
        }
        if !categories
            .iter()
            .any(|(id, _)| id == &self.runtime_category)
        {
            self.runtime_category = categories
                .first()
                .map(|(id, _)| id.clone())
                .unwrap_or_default();
        }
        let mut edits = Vec::new();
        if categories.is_empty() {
            crate::kit::empty_state(
                ui,
                if en {
                    "No runtime settings."
                } else {
                    "暂无运行设置。"
                },
                false,
            );
            return;
        }
        self.runtime_category =
            crate::settings_tabs(ui, "runtime-tabs", &categories, &self.runtime_category);
        crate::kit::scroll_body(
            ui,
            ("runtime-category", self.runtime_category.as_str()),
            |ui| {
                let mut shown = false;
                for item in &items {
                    if txt(item, "category") != self.runtime_category {
                        continue;
                    }
                    if shown {
                        settings_row_divider(ui);
                    }
                    shown = true;
                    let key = txt(item, "key").to_owned();
                    if item["secret"] == true || txt(item, "kind") == "json" {
                        let is_json = txt(item, "kind") == "json";
                        let field = self.runtime_secrets.entry(key.clone()).or_default();
                        if is_json {
                            if item["value"] == "configured" {
                                field.load(api, "runtime", "setting", &key);
                            } else {
                                let raw = item["value"].as_str().unwrap_or_default().trim();
                                let value = if raw.is_empty()
                                    || serde_json::from_str::<Value>(raw).is_ok()
                                {
                                    raw.to_owned()
                                } else {
                                    runtime_default(item).to_owned()
                                };
                                field.adopt(value);
                            }
                        }
                        let mut clear = false;
                        let mut commit = false;
                        ui.push_id(&key, |ui| {
                            if is_json {
                                (clear, commit) = runtime_json_control(ui, item, field, en);
                            } else {
                                (clear, commit) = runtime_secret_control(ui, item, field, en);
                            }
                        });
                        if clear {
                            field.stage(api, "runtime", "setting", &key, true);
                        } else if commit {
                            field.stage(api, "runtime", "setting", &key, false);
                        }
                    } else if let Some(Value::String(value)) = self.runtime_values.get_mut(&key) {
                        let key_for_edit = key.clone();
                        ui.push_id(&key, |ui| {
                            if let Some(next) = runtime_control(ui, item, value, en) {
                                edits.push((key_for_edit, next));
                            }
                        });
                    }
                }
            },
        );
        for (key, next) in edits {
            let previous = self.runtime_original[&key]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if next != previous {
                self.runtime_original[key.as_str()] = next.clone().into();
                self.runtime_values[key.as_str()] = next.clone().into();
                self.runtime_pending
                    .push(api.save_runtime_setting(&key, &next));
            }
        }
    }
    fn diff(&self) -> Value {
        let mut diff = json!({});
        for key in [
            "enabled",
            "url",
            "username",
            "sync_interval_minutes",
            "timeout_seconds",
        ] {
            if self.original[key] != self.draft[key] {
                diff[key] = self.draft[key].clone()
            }
        }
        diff
    }
    fn webdav_poll(&mut self, api: &mut Api) {
        let en = api.english();
        if let Some((id, operation)) = self.webdav_sync_pending
            && let Some(reply) = api.take(id)
        {
            self.webdav_sync_pending = None;
            match reply {
                Ok(value) => {
                    let decision = value["action_summary"]["action"].as_str().unwrap_or("sync");
                    let message = if en {
                        format!("WebDAV sync completed: {decision}.")
                    } else {
                        match decision {
                            "push" => "WebDAV 同步完成：已上传本地配置。",
                            "pull" => "WebDAV 同步完成：已采用远端配置。",
                            "merge" => "WebDAV 同步完成：已合并两端配置。",
                            _ => "WebDAV 同步完成：两端已经一致。",
                        }
                        .to_owned()
                    };
                    self.webdav_error = None;
                    api.notice(message);
                    if operation.starts_with("resolve-") {
                        self.webdav_conflict_open = false;
                        self.webdav_conflict_pair = None;
                    }
                    api.refresh();
                }
                Err(error) => {
                    self.webdav_error = Some(error.clone());
                    api.error(error);
                    api.refresh();
                }
            }
        }
        if let Some((id, document)) = self.webdav_compare_pending.clone()
            && let Some(reply) = api.take(id)
        {
            self.webdav_compare_pending = None;
            match reply {
                Ok(pair) => {
                    if self.webdav_conflict_document == document {
                        self.webdav_conflict_pair = Some(pair);
                    }
                }
                Err(_) => {
                    // The comparison surface has one reader-facing meaning for
                    // a failed read: the two texts are unavailable. Core's raw
                    // error names editor leases and document ids that this
                    // window cannot act on, so keep that detail out of the
                    // conflict footer and let either side still be kept.
                    self.webdav_error = Some(webdav_conflict_unavailable(en).into());
                }
            }
        }
        if !self.webdav_conflict_open {
            self.webdav_show_contents = false;
            self.webdav_compare_pending = None;
            self.webdav_conflict_pair = None;
        }
    }
    fn request_webdav_conflict(&mut self, api: &mut Api, document: String) {
        if self.webdav_compare_pending.is_some() {
            return;
        }
        self.webdav_conflict_document.clone_from(&document);
        self.webdav_show_contents = false;
        self.webdav_conflict_pair = None;
        self.webdav_error = None;
        self.webdav_compare_pending = Some((
            api.ipc("editor", json!({"domain":"webdav","document":document})),
            document,
        ));
    }
    fn start_webdav_sync(&mut self, api: &mut Api, action: &'static str) {
        if self.webdav_sync_pending.is_some() {
            return;
        }
        self.webdav_error = None;
        self.webdav_sync_pending = Some((
            api.operation(
                "webdav",
                action,
                json!({"sections":["runtime","providers_models"]}),
            ),
            action,
        ));
    }
    pub fn webdav(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        self.webdav_poll(api);
        let now = ui.input(|input| input.time);
        if now >= self.webdav_refresh_at
            && !api.loading
            && !api.busy
            && !api.committing
            && !self.webdav_open
            && self.pending.is_none()
            && self.webdav_sync_pending.is_none()
            && self.webdav_compare_pending.is_none()
        {
            self.webdav_refresh_at = now + 30.0;
            api.refresh();
        }
        let refresh_in = self.webdav_refresh_at - now;
        if refresh_in > 0.0 {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(refresh_in));
        }
        let en = api.english();
        let tokens = ui.tokens();
        let snapshot = api.snapshot.clone();
        let dav = &snapshot["domains"]["webdav"];
        let enabled = dav["enabled"] == true;
        let host = webdav_host(dav["url"].as_str().unwrap_or_default());
        crate::kit::scroll_body(ui, "webdav-body", |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.;
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.;
                    ui.add(egui::Label::new(RichText::new(if en {
                        "WebDAV Sync"
                    } else {
                        "WebDAV 同步"
                    })));
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.;
                        ui.add(
                            egui::Label::new(
                                RichText::new(if enabled {
                                    if en { "On" } else { "已开启" }
                                } else if en {
                                    "Off"
                                } else {
                                    "未开启"
                                })
                                .size(12.)
                                .color(tokens.muted_foreground),
                            )
                            .truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(if en {
                                    format!(
                                        "Server: {}",
                                        if host.is_empty() { "Not set" } else { &host }
                                    )
                                } else {
                                    format!(
                                        "服务器：{}",
                                        if host.is_empty() { "未设置" } else { &host }
                                    )
                                })
                                .size(12.)
                                .color(tokens.muted_foreground),
                            )
                            .truncate(),
                        );
                        if let Some(at) = dav["last_sync"]["at"].as_str() {
                            let time = format_action_timestamp(at);
                            let failed = dav["last_result"]["ok"] == false
                                && matches!(
                                    dav["last_result"]["action"].as_str(),
                                    Some("sync" | "push" | "pull")
                                );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if en {
                                        format!(
                                            "Last sync: {time}{}",
                                            if failed { " failed" } else { "" }
                                        )
                                    } else {
                                        format!(
                                            "上次同步：{time}{}",
                                            if failed { "（失败）" } else { "" }
                                        )
                                    })
                                    .size(12.)
                                    .color(if failed {
                                        tokens.destructive
                                    } else {
                                        tokens.muted_foreground
                                    }),
                                )
                                .truncate(),
                            );
                            if failed {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(webdav_failure_remedy(
                                            dav["last_result"]["code"].as_str().unwrap_or(""),
                                            en,
                                        ))
                                        .size(12.)
                                        .color(tokens.muted_foreground),
                                    )
                                    .truncate(),
                                );
                            }
                        }
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if en { "Settings" } else { "设置" };
                    if kit::Button::secondary(label).show(ui).clicked() {
                        self.webdav_open = true;
                        self.webdav_conflict_open = false;
                    }
                });
            });
            if let Some(error) = &self.webdav_error {
                crate::kit::error_text(ui, error);
            }
        });
        if self.webdav_open {
            let ctx = ui.ctx().clone();
            let title = if en {
                "WebDAV Sync Settings"
            } else {
                "WebDAV 同步设置"
            };
            let conflict = self.webdav_conflict_open;
            // AppKit places this child's content in a 600 x 401 point area,
            // which makes the measured outer window 600 x 433.  The conflict
            // comparison is explicitly resized to 900 x 620 (inside its
            // native frame).  winit's inner size is the area below the title
            // bar, so using the outer numbers here added 32 pt to the window.
            let inner_size = if conflict {
                egui::Vec2::new(900., 620.)
            } else {
                egui::Vec2::new(600., 401.)
            };
            let min_inner_size = if cfg!(target_os = "macos") {
                // The AppKit route minimum is a frame minimum (520 x 400).
                egui::Vec2::new(520., 368.)
            } else {
                egui::Vec2::new(520., 400.)
            };
            let viewport_id = egui::ViewportId::from_hash_of("webdav-settings-viewport");
            let builder = crate::providers::viewport::native_child_viewport(
                title,
                inner_size,
                min_inner_size,
                true,
            );
            let dav_clone = dav.clone();
            let mut viewport_close = false;
            if ctx.embed_viewports() {
                let (_, closed) = crate::providers::viewport::web_dialog(
                    &ctx,
                    egui::Id::new("webdav-settings-window"),
                    title,
                    inner_size,
                    |ui| {
                        if conflict {
                            self.webdav_conflict_window(ui, api, &dav_clone);
                        } else {
                            self.webdav_form(ui, api);
                        }
                    },
                );
                viewport_close = closed;
            } else {
                ctx.show_viewport_immediate(viewport_id, builder, |ctx, _| {
                    let tokens = ctx.tokens();
                    record_child_viewport(ctx, viewport_id);
                    let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
                    viewport_close = ctx.input(|input| input.viewport().close_requested())
                        || (escape && !egui::Popup::is_any_open(ctx));
                    egui::CentralPanel::default()
                        .frame(if conflict {
                            egui::Frame::NONE
                                .fill(tokens.background)
                                .inner_margin(egui::Margin::same(24))
                        } else {
                            egui::Frame::NONE.fill(tokens.background)
                        })
                        .show_inside(ctx, |ui| {
                            if conflict {
                                crate::scroll::PersistentVertical::new()
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        self.webdav_conflict_window(ui, api, &dav_clone);
                                    });
                            } else {
                                self.webdav_form(ui, api);
                            }
                        });
                });
            }
            let open = self.webdav_open && !viewport_close;
            if !open {
                if !api.committing {
                    if self.webdav_secret_staged {
                        self.webdav_secret_staged = false;
                        api.commit("webdav", false);
                    }
                    self.webdav_password.reset();
                    self.webdav_error = None;
                    self.reset();
                }
                self.webdav_conflict_open = false;
            }
            self.webdav_open = open;
        }
    }

    fn webdav_conflict_window(&mut self, ui: &mut egui::Ui, api: &mut Api, dav: &Value) {
        let en = api.english();
        let files = webdav_conflict_files(dav);
        let offered: Vec<_> = files.iter().filter(|(_, _, changed)| *changed).collect();
        if offered.is_empty() {
            self.webdav_conflict_open = false;
            return;
        }
        let mut selected = offered
            .iter()
            .position(|file| file.0 == self.webdav_conflict_document)
            .unwrap_or_default();
        ui.horizontal(|ui| {
            use shadcn_egui::icons::lucide::{EYE, EYE_OFF};
            let labels: Vec<_> = offered
                .iter()
                .map(|file| match file.0.as_str() {
                    "disabled_models" if en => "Disabled Models",
                    "disabled_models" => "停用的模型",
                    "relay_accounts" if en => "Relay Accounts",
                    "relay_accounts" => "中转站账号",
                    _ if en => "Configuration",
                    _ => "配置",
                })
                .collect();
            ui.allocate_ui(egui::vec2(ui.available_width() - 40., 32.), |ui| {
                if labels.len() == 1 {
                    ui.label(labels[0]);
                } else {
                    ui.add_enabled_ui(self.webdav_compare_pending.is_none(), |ui| {
                        crate::section_tabs(ui, "webdav-conflict-files", &mut selected, &labels);
                    });
                }
            });
            let toggle = match (self.webdav_show_contents, en) {
                (true, true) => "Hide contents",
                (true, false) => "隐藏原文",
                (false, true) => "Show contents (includes secrets)",
                (false, false) => "显示原文（含密钥）",
            };
            let icon = if self.webdav_show_contents {
                &EYE_OFF
            } else {
                &EYE
            };
            if kit::tool_button(ui, icon, toggle, self.webdav_conflict_pair.is_some()).clicked() {
                self.webdav_show_contents = !self.webdav_show_contents;
            }
        });
        ui.add_space(6.);
        if offered[selected].0 != self.webdav_conflict_document {
            self.webdav_conflict_document
                .clone_from(&offered[selected].0);
            self.webdav_conflict_pair = None;
            self.webdav_error = None;
        }
        let comparable = dav["conflict"]["comparable"] == true;
        if comparable
            && self.webdav_conflict_pair.is_none()
            && self.webdav_compare_pending.is_none()
            && self.webdav_error.is_none()
        {
            let document = self.webdav_conflict_document.clone();
            self.request_webdav_conflict(api, document);
        }
        if self.webdav_compare_pending.is_some() {
            ui.horizontal(|ui| {
                crate::spinner::show(ui);
                ui.label(if en {
                    "Reading both sides…"
                } else {
                    "正在读取两侧…"
                });
            });
        } else if let Some(pair) = &self.webdav_conflict_pair {
            let local = pair["text"].as_str().unwrap_or_default();
            let remote = pair["baseline"].as_str().unwrap_or_default();
            let language = webdav_conflict_language(&self.webdav_conflict_document);
            webdav_conflict_editor(
                ui,
                local,
                remote,
                language,
                en,
                &self.webdav_conflict_document,
                self.webdav_show_contents,
            );
        } else {
            let message = self
                .webdav_error
                .as_deref()
                .unwrap_or_else(|| webdav_conflict_unavailable(en));
            ui.add_space(64.);
            ui.vertical_centered(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(message)
                            .size(12.)
                            .color(ui.tokens().muted_foreground),
                    )
                    .wrap(),
                );
            });
        }
        ui.add_space(8.);
        ui.separator();
        let busy = self.webdav_sync_pending.is_some();
        let footer = webdav_conflict_footer(
            en,
            self.webdav_compare_pending.is_some(),
            busy,
            self.webdav_error.as_deref(),
            self.webdav_conflict_pair.is_some(),
            dav["conflict"]["at"].as_str().unwrap_or(""),
        );
        ui.add(
            egui::Label::new(
                RichText::new(footer)
                    .size(12.)
                    .color(ui.tokens().muted_foreground),
            )
            .wrap(),
        );
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 28.),
            egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
            |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6., 6.);
                let pending_action = self.webdav_sync_pending.as_ref().map(|(_, action)| *action);
                let keep_local = if en { "Keep Local" } else { "以本机为准" };
                let keep_local_button = kit::Button::destructive(keep_local)
                    .enabled(!busy)
                    .busy(pending_action == Some("resolve-local"));
                let keep_local_width = keep_local_button.measured_width(ui);
                if keep_local_button.width(keep_local_width).show(ui).clicked() {
                    self.start_webdav_sync(api, "push");
                    if let Some((id, action)) = &mut self.webdav_sync_pending {
                        *action = "resolve-local";
                        let _ = id;
                    }
                }
                let keep_remote = if en { "Keep Remote" } else { "以远端为准" };
                let keep_remote_button = kit::Button::destructive(keep_remote)
                    .enabled(!busy)
                    .busy(pending_action == Some("resolve-remote"));
                let keep_remote_width = keep_remote_button.measured_width(ui);
                if keep_remote_button
                    .width(keep_remote_width)
                    .show(ui)
                    .clicked()
                {
                    self.start_webdav_sync(api, "pull");
                    if let Some((id, action)) = &mut self.webdav_sync_pending {
                        *action = "resolve-remote";
                        let _ = id;
                    }
                }
                let back = if en {
                    "Back to Settings"
                } else {
                    "返回设置"
                };
                if kit::Button::secondary(back)
                    .enabled(!busy)
                    .show(ui)
                    .clicked()
                {
                    self.webdav_conflict_open = false;
                }
            },
        );
    }

    fn webdav_form(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        if let Some(outcome) = self.webdav_password.poll(api) {
            match outcome {
                SecretOutcome::Loaded => {}
                SecretOutcome::Written => {
                    self.webdav_secret_staged = true;
                    self.webdav_error = None;
                }
                SecretOutcome::Failed => {
                    let error = self
                        .webdav_password
                        .error
                        .clone()
                        .unwrap_or_else(|| "无法暂存密码。".into());
                    self.webdav_error = Some(error);
                }
            }
        }
        if let Some((id, probe)) = self.pending
            && let Some(result) = api.take(id)
        {
            self.pending = None;
            match result {
                Err(message) => {
                    self.webdav_error = Some(message);
                    self.webdav_status = None;
                }
                Ok(v) if probe => {
                    if v["ok"] != true {
                        self.webdav_error = Some(if en {
                            "Connection failed. Check the server address, credentials, and network."
                        } else {
                            "连接失败，请核对服务器地址、凭证和网络。"
                        }
                        .into());
                        self.webdav_status = None;
                    } else {
                        self.webdav_error = None;
                        self.webdav_status = Some(if v["writable"] == false {
                            if en {
                                "Connected; the collection is read-only."
                            } else {
                                "连接成功，目录只读。"
                            }
                        } else if v["detail"] == "WebDAV collection does not exist yet" {
                            if en {
                                "Connected; the remote collection will be created on first sync."
                            } else {
                                "连接成功，远端目录尚未创建。"
                            }
                        } else if en {
                            "Connection succeeded."
                        } else {
                            "连接成功。"
                        }
                        .into());
                    }
                    if !self.changed() {
                        api.refresh()
                    }
                }
                Ok(_) => {
                    self.webdav_secret_staged = false;
                    self.webdav_error = None;
                    self.webdav_status = None;
                    self.webdav_open = false;
                    self.reset();
                }
            }
        }
        let dav = api.snapshot["domains"]["webdav"].clone();
        if !dav["error"].is_null() {
            ui.colored_label(
                ui.tokens().destructive,
                if en {
                    "Cannot read WebDAV settings. Check webdav-sync.json and reload."
                } else {
                    "无法读取 WebDAV 设置。请检查 webdav-sync.json 后重载。"
                },
            );
            return;
        }
        if !self.changed() && self.webdav_secret_staged && dav["password_configured"] == true {
            self.original = dav.clone();
            self.draft = dav.clone();
        } else if !self.changed() && dav != self.original {
            self.original = dav.clone();
            self.draft = self.original.clone();
        }
        let mut interval_text = webdav_number_text(&self.draft["sync_interval_minutes"], "30");
        let mut timeout_text = webdav_number_text(&self.draft["timeout_seconds"], "30");
        let interval_error = webdav_number_error(&interval_text, 0, 1440, en);
        let timeout_error = webdav_number_error(&timeout_text, 1, 600, en);
        let conflict_files = webdav_conflict_files(&dav);
        let conflict_changed = conflict_files.iter().any(|(_, _, changed)| *changed);
        let conflict_comparable = dav["conflict"]["comparable"] == true;
        let mut enabled = self.draft["enabled"] == true;
        let saving = self.pending.as_ref().is_some_and(|(_, probe)| !*probe) || api.committing;
        let syncing = self.webdav_sync_pending.is_some();
        let field_locked = saving;
        let compact = ui.available_width() < 468.;
        let status = if self.pending.as_ref().is_some_and(|(_, probe)| *probe) {
            Some(
                if en {
                    "Testing connection…"
                } else {
                    "正在测试连接…"
                }
                .to_owned(),
            )
        } else if saving {
            Some(if en { "Saving…" } else { "正在保存…" }.to_owned())
        } else if syncing {
            Some(if en { "Syncing…" } else { "正在同步…" }.to_owned())
        } else {
            self.webdav_error
                .clone()
                .or_else(|| self.webdav_status.clone())
        };
        let inset = if compact { 8 } else { 20 };
        let status = status.map(|text| {
            ui.painter().layout(
                text,
                egui::FontId::proportional(13.),
                if self.webdav_error.is_some() {
                    ui.tokens().destructive
                } else {
                    ui.tokens().muted_foreground
                },
                (ui.available_width() - 2. * inset as f32).max(1.),
            )
        });
        let gap = ui.spacing().item_spacing.y;
        let status_height = status.as_ref().map_or(0., |text| text.size().y + gap);
        let body_height = (ui.available_height() - 46. - gap - status_height).max(120.);
        let mut close_requested = false;
        let mut save_requested = false;
        ui.allocate_ui_with_layout(
            egui::Vec2::new(ui.available_width(), body_height),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                crate::scroll::PersistentVertical::new()
                    .id_salt("webdav-form-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .fill(ui.tokens().background)
                            .inner_margin(egui::Margin::same(if compact { 8 } else { 24 }))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 10.;
                                webdav_field(
                                    ui,
                                    if en {
                                        "Enable WebDAV sync"
                                    } else {
                                        "启用 WebDAV 同步"
                                    },
                                    None,
                                    |ui| {
                                        ui.add_enabled_ui(!field_locked, |ui| {
                                            if switch(ui, &mut enabled).changed() {
                                                self.draft["enabled"] = enabled.into();
                                            }
                                        });
                                    },
                                );
                                webdav_field(ui, "", None, |ui| {
                                    let label = if en {
                                        "Sync now"
                                    } else {
                                        "触发一次同步"
                                    };
                                    let sync = kit::Button::primary(label)
                                        .icon(&shadcn_egui::icons::lucide::REFRESH_CW)
                                        .enabled(self.draft["enabled"] == true && !saving)
                                        .busy(syncing);
                                    let sync_width = sync.measured_width(ui);
                                    if sync.width(sync_width).show(ui).clicked()
                                        && self.webdav_sync_pending.is_none()
                                    {
                                        self.start_webdav_sync(api, "sync");
                                    }
                                });
                                if conflict_changed {
                                    webdav_field(
                                        ui,
                                        if en {
                                            "Both sides changed the same thing"
                                        } else {
                                            "两端改了同一处"
                                        },
                                        Some(if en {
                                            "These edits cannot be merged. Compare the local and remote copies, then keep one side."
                                        } else {
                                            "这两份改动互相冲突，无法自动合并。比较本机与远端，然后保留其中的一侧。"
                                        }),
                                        |ui| {
                                            let label = if en {
                                                "Compare and Choose…"
                                            } else {
                                                "比较并选择…"
                                            };
                                            let compare = kit::Button::secondary(label)
                                                .enabled(!saving);
                                            let width = compare.measured_width(ui).max(136.);
                                            if compare.width(width).show(ui).clicked()
                                            {
                                                self.webdav_conflict_open = true;
                                                let document = conflict_files
                                                    .iter()
                                                    .find(|(_, _, changed)| *changed)
                                                    .map(|(document, _, _)| document.clone())
                                                    .unwrap_or_else(|| "config".into());
                                                if conflict_comparable {
                                                    self.request_webdav_conflict(api, document);
                                                } else {
                                                    self.webdav_conflict_document = document;
                                                    self.webdav_conflict_pair = None;
                                                    self.webdav_compare_pending = None;
                                                    self.webdav_error = None;
                                                }
                                            }
                                        },
                                    );
                                }
                                webdav_field(ui, "WebDAV URL", None, |ui| {
                                    if let Value::String(s) = &mut self.draft["url"] {
                                        let width = ui.available_width().clamp(160., 420.);
                                        native_text_field(
                                            ui,
                                            "webdav-url",
                                            s,
                                            width,
                                            !field_locked,
                                            "https://dav.example.com/remote.php/dav/files/me",
                                        );
                                    }
                                });
                                webdav_field(ui, if en { "Username" } else { "用户名" }, None, |ui| {
                                    if let Value::String(s) = &mut self.draft["username"] {
                                        native_text_field(
                                            ui,
                                            "webdav-username",
                                            s,
                                            if compact { ui.available_width() } else { 160. },
                                            !field_locked,
                                            "",
                                        );
                                    }
                                });
                                webdav_field(ui, if en { "Password" } else { "密码" }, None, |ui| {
                                    let configured = self.original["password_configured"] == true
                                        || self.webdav_secret_staged;
                                    let password_enabled =
                                        !field_locked && !self.webdav_password.busy();
                                    let response = secret_text_field(
                                        ui,
                                        "webdav-password",
                                        &mut self.webdav_password.value,
                                        if compact { ui.available_width() } else { 260. },
                                        password_enabled,
                                        if configured {
                                            if en {
                                                "leave blank to keep current password"
                                            } else {
                                                "留空以保留当前密码"
                                            }
                                        } else if en {
                                            "optional"
                                        } else {
                                            "可选"
                                        },
                                    );
                                    if !self.webdav_password.value.trim().is_empty()
                                        && (response.lost_focus()
                                            || response.has_focus()
                                                && ui.input(|input| {
                                                    input.key_pressed(egui::Key::Enter)
                                                }))
                                    {
                                        self.webdav_password.stage(
                                            api,
                                            "webdav",
                                            "password",
                                            "",
                                            false,
                                        );
                                    }
                                });
                                webdav_field(
                                    ui,
                                    if en { "Remote File" } else { "远端文件" },
                                    None,
                                    |ui| {
                                        let label = if en {
                                            "Test connection"
                                        } else {
                                            "测试连接"
                                        };
                                        let testing = self
                                            .pending
                                            .as_ref()
                                            .is_some_and(|(_, probe)| *probe);
                                        let test = kit::Button::secondary(label)
                                            .icon(&shadcn_egui::icons::lucide::PLUG)
                                            .enabled(!saving && (self.pending.is_none() || testing))
                                            .busy(testing);
                                        let button_width = test.measured_width(ui).max(92.);
                                        let text_width =
                                            (ui.available_width() - button_width - 6.).max(80.);
                                        crate::kit::value_label(
                                            ui,
                                                RichText::new(
                                                    dav["remote_name"]
                                                        .as_str()
                                                        .unwrap_or("young-router-config.json"),
                                                )
                                                .size(13.)
                                                .color(ui.tokens().muted_foreground),
                                            text_width,
                                            crate::form::INPUT_HEIGHT,
                                        );
                                        if test.width(button_width).show(ui).clicked()
                                            && self.pending.is_none()
                                        {
                                            let mut p = json!({"domain":"webdav"});
                                            if self.changed() {
                                                let mut v = self.diff();
                                                v.as_object_mut().unwrap().remove("enabled");
                                                p["values"] = v;
                                            }
                                            self.webdav_error = None;
                                            self.webdav_status = None;
                                            self.pending = Some((api.ipc("probe", p), true));
                                        }
                                    },
                                );
                                let interval_invalid = interval_error.is_some();
                                webdav_field(
                                    ui,
                                    if en { "Sync Every" } else { "同步间隔" },
                                    Some(if en {
                                        "Once sync is on, an automatic sync runs on this interval. 0 means only when you press the button."
                                    } else {
                                        "开启同步后按此间隔自动同步，填 0 表示只手动同步。"
                                    }),
                                    |ui| {
                                        let response = native_text_field_invalid(
                                            ui,
                                            "webdav-sync-interval",
                                            &mut interval_text,
                                            84.,
                                            !field_locked,
                                            "",
                                            interval_invalid,
                                        );
                                        if response.changed() {
                                            self.draft["sync_interval_minutes"] = interval_text
                                                .parse::<u64>()
                                                .map(Into::into)
                                                .unwrap_or_else(|_| json!(interval_text));
                                        }
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(if en { "minutes" } else { "分钟" })
                                                    .size(13.)
                                                    .color(ui.tokens().foreground),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                                let timeout_invalid = timeout_error.is_some();
                                webdav_field(
                                    ui,
                                    if en { "HTTP Timeout" } else { "HTTP 超时" },
                                    None,
                                    |ui| {
                                        let response = native_text_field_invalid(
                                            ui,
                                            "webdav-timeout",
                                            &mut timeout_text,
                                            84.,
                                            !field_locked,
                                            "",
                                            timeout_invalid,
                                        );
                                        if response.changed() {
                                            self.draft["timeout_seconds"] = timeout_text
                                                .parse::<f64>()
                                                .map(Into::into)
                                                .unwrap_or_else(|_| json!(timeout_text));
                                        }
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(if en { "seconds" } else { "秒" })
                                                    .size(13.)
                                                    .color(ui.tokens().foreground),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                            });
                    });
            },
        );
        let pending_write = self.changed() || self.webdav_secret_staged;
        egui::Frame::NONE
            .fill(ui.tokens().background)
            .inner_margin(egui::Margin {
                left: inset,
                right: inset,
                top: 8,
                bottom: 8,
            })
            .show(ui, |ui| {
                if let Some(status) = status {
                    ui.label(status);
                }
                ui.horizontal(|ui| {
                    ui.set_min_height(30.);
                    ui.spacing_mut().item_spacing.x = 6.;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let save_enabled = !api.committing && !saving && !syncing && pending_write;
                        let save_label = if en {
                            "Save and Close"
                        } else {
                            "保存并关闭"
                        };
                        if kit::Button::primary(save_label)
                            .enabled(save_enabled)
                            .busy(saving)
                            .show(ui)
                            .clicked()
                        {
                            save_requested = true;
                        }
                        let close_label = if en { "Close" } else { "关闭" };
                        if kit::Button::secondary(close_label)
                            .enabled(!saving)
                            .show(ui)
                            .clicked()
                        {
                            close_requested = true;
                        }
                    });
                });
            });
        if save_requested {
            if let Some(error) = interval_error.or(timeout_error) {
                self.webdav_error = Some(error);
                self.webdav_status = None;
            } else {
                self.webdav_error = None;
                self.webdav_status = None;
                self.pending = Some((api.dispatch_apply("webdav", "patch", self.diff()), false));
            }
        }
        if close_requested {
            self.webdav_open = false;
            if self.webdav_secret_staged {
                self.webdav_secret_staged = false;
                api.commit("webdav", false);
            }
            self.webdav_password.reset();
            self.webdav_error = None;
            self.webdav_status = None;
            self.reset();
        }
    }
    fn request_logs(&mut self, api: &mut Api, tab: &str) {
        if self.logs_id.is_some() {
            return;
        }
        self.logs_request_tab = Some(match tab {
            "requests" => "requests",
            "route-trace" => "route-trace",
            "service" => "service",
            "actions" => "actions",
            "recovery" => "recovery",
            "online-usage" => "online-usage",
            "scheduled-tasks" => "scheduled-tasks",
            _ => "requests",
        });
        let mut params = json!({"tab": tab});
        // A browser can be in a different time zone from the gateway and can
        // change zones while the same session and filter are still active.
        #[cfg(target_arch = "wasm32")]
        if tab != "scheduled-tasks" {
            let Ok(zone) = iana_time_zone::get_timezone() else {
                self.log_error = Some(if api.english() {
                    "Cannot determine the browser time zone.".into()
                } else {
                    "无法获取浏览器时区。".into()
                });
                return;
            };
            params["time_zone"] = zone.into();
        }
        if let Some(log) = &self.log
            && log["tab"] == tab
            && let Some(revision) = self.log_revision
        {
            params["revision"] = revision.into();
        }
        self.logs_id = Some(api.ipc("logs", params));
    }

    fn control_logs(&mut self, api: &mut Api, tab: &str, action: &'static str, payload: Value) {
        if self.logs_control_pending.is_some() {
            return;
        }
        if let Some(id) = self.logs_id.take() {
            api.discard_read(id);
            self.logs_request_tab = None;
        }
        self.log_error = None;
        if tab == "online-usage" {
            self.online_usage_pending_action = Some(action);
        }
        let mut fields = payload.as_object().cloned().unwrap_or_default();
        fields.insert("tab".into(), tab.into());
        self.logs_control_pending =
            Some((api.operation("logs", action, Value::Object(fields)), action));
    }

    fn switch_log_tab(&mut self, previous: &'static str, current: &'static str) {
        if matches!(previous, "requests" | "route-trace" | "service" | "actions")
            && let (Some(revision), Some(log)) = (self.log_revision, self.log.take())
            && log["tab"] == previous
        {
            // Only completed groups belong to this snapshot. Drop in-flight work
            // and transient scroll state when leaving the tab.
            self.cached_logs.insert(
                previous,
                CachedLog {
                    revision,
                    log,
                    grouped: self.route_trace_scroll.grouped.take(),
                },
            );
        }
        self.open_logs_tab(current);
        self.logs_older_retry_at = None;
        if let Some(cached) = self.cached_logs.remove(current) {
            self.log_revision = Some(cached.revision);
            self.filter = cached.log["filter"].as_str().unwrap_or_default().to_owned();
            self.log = Some(cached.log);
            self.route_trace_scroll.grouped = cached.grouped;
        }
    }

    pub fn logs(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        self.log_body(ui, api);
        // Keep the selected record's viewport alive even during regrouping or
        // a poll that temporarily has no rows. Skipping one frame closes it.
        self.log_detail_window(ui.ctx(), api.english());
    }

    fn log_body(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        const TABS: [(&str, &str, &str); 7] = [
            ("requests", "Requests", "请求"),
            ("route-trace", "Route Trace", "路由跟踪"),
            ("service", "Service", "服务"),
            ("actions", "Menu", "操作"),
            ("recovery", "Recovery / Cooldown", "恢复 / 冷却"),
            ("online-usage", "Online Usage", "在线用量"),
            ("scheduled-tasks", "Scheduled Tasks", "定时任务"),
        ];
        let labels = TABS.map(|(_, english, chinese)| if en { english } else { chinese });
        let previous = self.tab;
        let mobile = crate::mobile::active(ui.ctx());
        crate::section_tabs(ui, "activity-tabs", &mut self.tab, &labels);
        let current_tab = TABS[self.tab].0;
        if self.tab != previous {
            let previous_tab = TABS[previous].0;
            if let Some(id) = self.logs_id.take() {
                api.discard_read(id);
                self.logs_request_tab = None;
            }
            self.switch_log_tab(previous_tab, current_tab);
            self.request_logs(api, current_tab);
        }
        let now = ui.ctx().input(|input| input.time);
        let poll_interval = match current_tab {
            "requests" | "recovery" => 1.0,
            "online-usage" => 15.0,
            _ => 5.0,
        };
        let last = *self.log_last_poll.get_or_insert(now);
        if now < last + poll_interval {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(
                    last + poll_interval - now,
                ));
        }
        if let Some(id) = self.logs_id
            && let Some(reply) = api.take(id)
        {
            self.logs_id = None;
            let requested_tab = self.logs_request_tab.take().unwrap_or(current_tab);
            let online_request = requested_tab == "online-usage";
            let requested_source =
                online_request && self.online_usage_pending_source.take().is_some();
            if online_request {
                self.online_usage_pending_action = None;
            }
            match reply {
                Ok(mut v) => {
                    self.log_error = None;
                    if requested_tab != current_tab {
                        self.log_last_poll = Some(now);
                        self.request_logs(api, current_tab);
                    } else {
                        if !v["log"].is_null() {
                            if !self.log_filter_queued
                                && let Some(filter) = v["log"]["filter"].as_str()
                                && self.filter != filter
                            {
                                self.filter = filter.to_owned();
                            }
                            if requested_tab == "requests" {
                                self.log_selected = self.log_selected.and_then(|selected| {
                                    refreshed_request_selection(
                                        self.log.as_deref()?,
                                        &v["log"],
                                        selected,
                                    )
                                });
                            } else if let Some(rows) = v["log"]["records"].as_array()
                                && self
                                    .log_selected
                                    .is_some_and(|selected| selected >= rows.len())
                            {
                                self.log_selected = None;
                            }
                            if let Some(source) = v["log"]["source_id"].as_str() {
                                self.online_usage_source = source.to_owned();
                            }
                            if requested_tab == "online-usage" {
                                let page = v["log"]["page"].as_u64().unwrap_or(1).max(1);
                                if self.online_usage_page_loaded != page
                                    || self.online_usage_page_draft.is_empty()
                                {
                                    self.online_usage_page_draft = page.to_string();
                                    self.online_usage_page_loaded = page;
                                }
                            }
                            self.log_revision = v["revision"].as_u64();
                            self.route_trace_scroll.grouped = None;
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                self.route_trace_scroll.pending = None;
                            }
                            if requested_tab != "requests" {
                                self.log_layout_signature = None;
                            }
                            self.log_cells = None;
                            self.log = Some(std::sync::Arc::new(v["log"].take()));
                        } else {
                            if requested_source {
                                self.log = None;
                            } else if self.log.is_none() {
                                self.log = Some(std::sync::Arc::new(Value::Null));
                            }
                        }
                    }
                }
                Err(e) => {
                    if requested_source {
                        // The rows still in hand belong to the previous relay;
                        // showing them under the newly selected source would
                        // misattribute another account's usage.
                        self.log = None;
                    }
                    if requested_tab != current_tab {
                        self.log_last_poll = Some(now);
                        self.request_logs(api, current_tab);
                    }
                    self.log_error = Some(e);
                }
            }
        }
        if let Some((id, action)) = self.logs_control_pending
            && let Some(reply) = api.take(id)
        {
            self.logs_control_pending = None;
            if action == "logs.load_older" {
                self.logs_older_retry_at = reply
                    .is_err()
                    .then_some(now + LOGS_LOAD_OLDER_RETRY_SECONDS);
            }
            let online_action =
                action == "logs.refresh_online_usage" || current_tab == "online-usage";
            match reply {
                Ok(_) => {
                    self.log_error = None;
                    if action == "logs.clear_recovery_and_cooldowns" {
                        self.log_selected = None;
                        self.clear_log_detail();
                    }
                    if action == "logs.set_time_range"
                        && current_tab == "online-usage"
                        && self.online_usage_source.is_empty()
                        && self.online_usage_range != "all"
                    {
                        self.online_usage_range_error = Some(
                            if en {
                                "Select a relay above to read its usage."
                            } else {
                                "请在上方选择一个中转站以查看其用量。"
                            }
                            .into(),
                        );
                    }
                    self.log_last_poll = Some(now);
                    self.request_logs(api, current_tab);
                    if current_tab != "online-usage" {
                        self.online_usage_pending_source = None;
                        self.online_usage_pending_action = None;
                    }
                }
                Err(error) => {
                    if online_action {
                        self.online_usage_pending_source = None;
                        self.online_usage_pending_action = None;
                    }
                    if action == "logs.set_time_range" {
                        self.online_usage_range = "all".into();
                        self.online_usage_range_error = Some(
                            if en {
                                "Something went wrong"
                            } else {
                                "发生错误"
                            }
                            .into(),
                        );
                    }
                    if action != "logs.load_older" {
                        api.error(error.clone());
                    }
                    self.log_error = Some(error);
                }
            }
        }
        if current_tab != "scheduled-tasks"
            && self.log_filter_queued
            && self.logs_id.is_none()
            && self.logs_control_pending.is_none()
            && self
                .log_filter_changed_at
                .is_some_and(|changed| now - changed >= 0.25)
        {
            self.log_filter_queued = false;
            self.control_logs(
                api,
                current_tab,
                "logs.set_filter",
                json!({"filter": self.filter}),
            );
        }
        if self.logs_id.is_none()
            && self.logs_control_pending.is_none()
            && self
                .log_last_poll
                .is_some_and(|last| now - last >= poll_interval)
        {
            self.log_last_poll = Some(now);
            self.request_logs(api, current_tab);
        }
        if self.log.is_none()
            && self.log_error.is_none()
            && self.logs_id.is_none()
            && self.logs_control_pending.is_none()
        {
            self.log_last_poll = Some(now);
            self.request_logs(api, current_tab);
        }
        let online_sources: Vec<(String, String, bool)> = self
            .log
            .as_ref()
            .and_then(|log| log["sources"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|source| match source {
                Value::String(id) => Some((id.clone(), id.clone(), true)),
                value => value["id"].as_str().map(|id| {
                    (
                        id.to_owned(),
                        value["label"]
                            .as_str()
                            .or_else(|| value["name"].as_str())
                            .unwrap_or(id)
                            .to_owned(),
                        value["available"].as_bool().unwrap_or(true),
                    )
                }),
            })
            .collect();
        let controls_enabled = self.logs_control_pending.is_none();
        ui.add_space(shadcn_egui::components::tabs::Tabs::content_gap(ui));
        if current_tab != "scheduled-tasks" {
            // Reserve the height of the online usage selectors on every filtered tab.
            let toolbar = egui::vec2(ui.available_width(), 32.);
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            let stacked =
                matches!(current_tab, "online-usage" | "recovery") && (mobile || toolbar.x < 520.);
            let filter = |ui: &mut egui::Ui, draft: &mut String| {
                ui.set_min_height(toolbar.y);
                ui.spacing_mut().item_spacing.x = 6.;
                ui.label(if en { "Filter" } else { "筛选" });
                let action_reserve = match current_tab {
                    _ if stacked => 0.,
                    // The filter and the command must use the same recipe measurement.
                    "recovery" => recovery_reset_width(ui, en) + 6.,
                    "online-usage" => 120. + 176. + 24. + 18.,
                    _ => 0.,
                };
                // The filter takes every point the row has left; only a
                // window too narrow for the actions keeps the 50 pt floor
                // the original macOS row declares.
                let filter_width = (ui.available_width() - action_reserve).max(50.);
                kit::search_field(
                    ui,
                    "logs-filter",
                    draft,
                    filter_width,
                    if en {
                        "Filter current tab"
                    } else {
                        "筛选当前标签"
                    },
                    en,
                )
                .changed()
            };
            let mut changed = stacked
                && ui
                    .allocate_ui_with_layout(toolbar, layout, |ui| filter(ui, &mut self.filter))
                    .inner;
            ui.allocate_ui_with_layout(toolbar, layout, |ui| {
                ui.set_min_height(toolbar.y);
                ui.spacing_mut().item_spacing.x = 6.;
                if !stacked {
                    changed = filter(ui, &mut self.filter);
                }
                if changed {
                    self.log_filter_queued = true;
                    self.log_filter_changed_at = Some(now);
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(250));
                    self.log_selected = None;
                }
                if current_tab == "online-usage" {
                    let ranges = [
                        ("all", "All time", "全部时间"),
                        ("today", "Today", "今天"),
                        ("7d", "Last 7 days", "近 7 天"),
                        ("30d", "Last 30 days", "近 30 天"),
                        ("custom", "Time range (local time)", "时间范围（本机时间）"),
                    ];
                    let range_labels: Vec<&str> = ranges
                        .iter()
                        .map(|(_, english, chinese)| if en { *english } else { *chinese })
                        .collect();
                    let mut selected = ranges
                        .iter()
                        .position(|(value, _, _)| *value == self.online_usage_range)
                        .unwrap_or(0);
                    if crate::kit::select(
                        ui,
                        "online-usage-range",
                        &mut selected,
                        &range_labels,
                        if stacked {
                            ((toolbar.x - 36.) * 0.44).min(160.)
                        } else {
                            120.
                        },
                        controls_enabled,
                        shadcn_egui::components::select::SelectSize::Default,
                    ) {
                        let value = ranges[selected].0;
                        self.online_usage_range_error = None;
                        if value == "custom" {
                            self.online_usage_range_draft
                                .clone_from(&self.online_usage_range_saved);
                            self.online_usage_range_prompt = true;
                        } else {
                            self.online_usage_range = value.to_owned();
                            let now_ms = web_time::SystemTime::now()
                                .duration_since(web_time::UNIX_EPOCH)
                                .map(|value| value.as_millis() as i64)
                                .unwrap_or_default();
                            let mut payload = json!({"until":now_ms});
                            match value {
                                "today" => {
                                    payload["since"] = json!(local_day_start_ms(now_ms));
                                }
                                "7d" => payload["since"] = json!(now_ms - 7 * 86_400_000),
                                "30d" => payload["since"] = json!(now_ms - 30 * 86_400_000),
                                _ => {
                                    if let Some(object) = payload.as_object_mut() {
                                        object.remove("until");
                                    }
                                }
                            }
                            self.control_logs(api, current_tab, "logs.set_time_range", payload);
                        }
                    }
                }
                if current_tab == "recovery" {
                    let clear_pending = matches!(
                        self.logs_control_pending,
                        Some((_, "logs.clear_recovery_and_cooldowns"))
                    );
                    let clicked = kit::Button::secondary(recovery_reset_label(en))
                        .busy(clear_pending)
                        .width(recovery_reset_width(ui, en))
                        .enabled(controls_enabled || clear_pending)
                        .show(ui)
                        .clicked();
                    if clicked && !clear_pending {
                        self.log_clear_confirm = true;
                    }
                }
                if current_tab == "online-usage" {
                    let picker_source = self
                        .online_usage_pending_source
                        .clone()
                        .unwrap_or_else(|| self.online_usage_source.clone());
                    let picker_enabled = controls_enabled
                        && self.online_usage_pending_source.is_none()
                        && self.online_usage_pending_action.is_none();
                    let placeholder = if en {
                        "Select a relay"
                    } else {
                        "选择中转站"
                    };
                    let mut source_ids: Vec<String> = vec![String::new()];
                    let mut source_labels: Vec<&str> = vec![placeholder];
                    for (id, label, available) in &online_sources {
                        if *available || *id == picker_source {
                            source_ids.push(id.clone());
                            source_labels.push(label.as_str());
                        }
                    }
                    let mut selected = source_ids
                        .iter()
                        .position(|id| *id == picker_source)
                        .unwrap_or(0);
                    if crate::kit::select(
                        ui,
                        "online-usage-source",
                        &mut selected,
                        &source_labels,
                        if stacked {
                            (ui.available_width() - 30.).max(40.)
                        } else {
                            176.
                        },
                        picker_enabled,
                        shadcn_egui::components::select::SelectSize::Default,
                    ) {
                        let id = source_ids[selected].clone();
                        self.online_usage_pending_source = Some(id.clone());
                        self.log_selected = None;
                        self.clear_log_detail();
                        self.control_logs(
                            api,
                            current_tab,
                            "logs.refresh_online_usage",
                            json!({"source_id": id}),
                        );
                    }
                    if kit::busy_tool_button(
                        ui,
                        &shadcn_egui::icons::lucide::REFRESH_CW,
                        if en { "Refresh usage" } else { "刷新用量" },
                        picker_enabled && !picker_source.is_empty(),
                        self.online_usage_pending_action == Some("logs.refresh_online_usage"),
                    )
                    .clicked()
                    {
                        self.log_selected = None;
                        self.clear_log_detail();
                        self.control_logs(api, current_tab, "logs.refresh_online_usage", json!({}));
                    }
                }
            });
            ui.add_space(4.);
        }
        if current_tab == "online-usage"
            && let Some(error) = &self.online_usage_range_error
        {
            // `logRangeMessageSlot` is one 16 pt line: the message and its hint
            // share the row instead of pushing the table down by a band.
            let invalid = if en {
                "Use YYYY-MM-DD HH:MM - YYYY-MM-DD HH:MM."
            } else {
                "时间格式应为 YYYY-MM-DD HH:MM - YYYY-MM-DD HH:MM。"
            };
            let (slot, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 16.), egui::Sense::hover());
            let mut row = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(slot)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            row.spacing_mut().item_spacing.x = 8.;
            let tokens = row.tokens();
            row.add(
                egui::Label::new(
                    RichText::new(error.as_str())
                        .size(12.)
                        .color(crate::theme::WARNING),
                )
                .truncate(),
            );
            if error == invalid {
                row.add(
                    egui::Label::new(
                        RichText::new(if en {
                            "The range uses local time; apply an empty range to show all time."
                        } else {
                            "起止时间采用本机时间；留空并应用可显示全部时间。"
                        })
                        .size(12.)
                        .color(tokens.muted_foreground),
                    )
                    .truncate(),
                );
            }
            ui.add_space(4.);
        }
        if self.log_clear_confirm {
            let title = if en {
                "Reset recovery and cooldown for every deployment?"
            } else {
                "重置所有部署的恢复与冷却？"
            };
            let message = if en {
                "This clears the saved failure cooldowns and recovery marks for the whole app, not just the rows on screen, so every deployment held back becomes eligible again for the next request. It cannot be undone."
            } else {
                "这会清除整个应用保存的失败冷却与恢复标记，不只是屏幕上显示的行；被暂缓的部署会立刻重新参与下一次请求的路由。此操作无法撤销。"
            };
            let result = show_decision_viewport(
                ui.ctx(),
                "logs-clear-confirm",
                egui::Id::new("logs-clear-confirm"),
                title,
                egui::Vec2::new(420., if en { 170. } else { 154. }),
                |ui, native| {
                    if native {
                        ui.add(
                            egui::Label::new(RichText::new(title).size(13.).semibold()).truncate(),
                        );
                        ui.add_space(11.);
                    }
                    ui.add(egui::Label::new(RichText::new(message).size(13.)).wrap());
                    ui.add_space(11.);
                    decision_buttons(
                        ui,
                        if en { "Cancel" } else { "取消" },
                        if en {
                            "Reset Recovery / Cooldown"
                        } else {
                            "重置恢复和冷却"
                        },
                        kit::DecisionKind::Destructive,
                    )
                },
            );
            match result {
                DecisionResult::Confirm => {
                    self.log_clear_confirm = false;
                    self.control_logs(
                        api,
                        current_tab,
                        "logs.clear_recovery_and_cooldowns",
                        json!({}),
                    );
                }
                DecisionResult::Cancel => self.log_clear_confirm = false,
                DecisionResult::Open => {}
            }
        }
        if self.online_usage_range_prompt {
            let mut apply_range = false;
            let mut cancel_range = false;
            let title = if en {
                "Time range (local time)"
            } else {
                "时间范围（本机时间）"
            };
            let draft = &mut self.online_usage_range_draft;
            let result = show_decision_viewport(
                ui.ctx(),
                "online-usage-range-prompt",
                egui::Id::new("online-usage-range-prompt"),
                title,
                egui::Vec2::new(260., 130.),
                |ui, native| {
                    if native {
                        ui.add(
                            egui::Label::new(RichText::new(title).size(13.).semibold()).truncate(),
                        );
                        ui.add_space(11.);
                    }
                    let response = native_text_field(
                        ui,
                        "online-usage-range-input",
                        draft,
                        ui.available_width(),
                        true,
                        "YYYY-MM-DD HH:MM - YYYY-MM-DD HH:MM",
                    );
                    let submitted = response.enabled()
                        && response.lost_focus()
                        && !egui::Popup::is_any_open(ui.ctx())
                        && ui.memory(|memory| memory.focused().is_none())
                        && ui.input(|input| input.events.iter().any(|event| matches!(event,
                            egui::Event::Key { key: egui::Key::Enter, pressed: true, repeat: false, modifiers, .. } if modifiers.is_none()
                        )));
                    ui.add_space(11.);
                    let buttons = decision_buttons(
                        ui,
                        if en { "Close" } else { "关闭" },
                        if en { "Apply" } else { "应用" },
                        kit::DecisionKind::Primary,
                    );
                    if buttons != DecisionResult::Open {
                        buttons
                    } else if submitted {
                        DecisionResult::Confirm
                    } else {
                        DecisionResult::Open
                    }
                },
            );
            match result {
                DecisionResult::Cancel => cancel_range = true,
                DecisionResult::Confirm => apply_range = true,
                DecisionResult::Open => {}
            }
            if cancel_range {
                self.online_usage_range_prompt = false;
                self.online_usage_range_draft
                    .clone_from(&self.online_usage_range_saved);
            } else if apply_range {
                let raw = self.online_usage_range_draft.trim();
                self.online_usage_range_saved = raw.to_owned();
                self.online_usage_range_prompt = false;
                if raw.is_empty() {
                    self.online_usage_range = "all".into();
                    self.online_usage_range_error = None;
                    self.control_logs(api, current_tab, "logs.set_time_range", json!({}));
                } else {
                    let pair = raw.split_once(" - ");
                    let bounds = pair.and_then(|(start, end)| {
                        Some((
                            parse_log_range_time(start, false)?,
                            parse_log_range_time(end, true)?,
                        ))
                    });
                    match bounds {
                        Some((since, until)) if since <= until => {
                            self.online_usage_range = "custom".into();
                            self.online_usage_range_error = None;
                            self.control_logs(
                                api,
                                current_tab,
                                "logs.set_time_range",
                                json!({"since":since,"until":until}),
                            );
                        }
                        _ => {
                            self.online_usage_range_error = Some(if en {
                                "Use YYYY-MM-DD HH:MM - YYYY-MM-DD HH:MM.".into()
                            } else {
                                "时间格式应为 YYYY-MM-DD HH:MM - YYYY-MM-DD HH:MM。".into()
                            });
                        }
                    }
                }
            }
        }
        // A failed read is not a read in progress: the surface says so while the
        // tab's own poll reconciles it, which is the whole reason the original
        // pane needs no retry control here.
        if self.log_error.is_some() && self.log.is_none() {
            log_empty_surface(
                ui,
                if en {
                    "The log could not be read."
                } else {
                    "日志读取失败。"
                },
                false,
            );
            return;
        }
        let Some(log) = self.log.clone() else {
            log_empty_surface(
                ui,
                if en {
                    "Loading log summary..."
                } else {
                    "正在加载日志摘要…"
                },
                true,
            );
            return;
        };
        if log["available"] == false && current_tab != "online-usage" {
            log_empty_surface(
                ui,
                if en {
                    "This log is currently unavailable."
                } else {
                    "此日志当前不可用。"
                },
                false,
            );
            return;
        }
        if current_tab == "scheduled-tasks" {
            self.scheduled_tasks_log(ui, &log, en);
            return;
        }
        if current_tab == "route-trace" {
            let requests = match self.route_trace_scroll.grouped_requests(&log, en, ui.ctx()) {
                Ok(rows) => rows,
                Err(error) => {
                    log_empty_surface(ui, error, false);
                    return;
                }
            };
            let Some(requests) = requests else {
                let visible = self.route_trace_scroll.visible.clone();
                if visible.is_empty() {
                    log_empty_surface(ui, if en { "Loading…" } else { "正在加载…" }, true);
                } else {
                    self.route_trace_log(ui, &visible, en);
                }
                return;
            };
            let requests = self.route_trace_scroll.requests_for_frame(requests, now);
            self.route_trace_log(ui, &requests, en);
            return;
        }
        let needle = self.filter.trim().to_lowercase();
        if current_tab == "online-usage"
            && (self.online_usage_pending_source.is_some()
                || log["records"].as_array().is_none_or(Vec::is_empty))
        {
            // A background poll should leave the settled empty message in place.
            let busy = self.online_usage_pending_source.is_some()
                || self.online_usage_pending_action.is_some()
                || self.logs_control_pending.is_some();
            let text = if busy {
                // The wait names the relay it reads, so a reader with several
                // logins knows which one is answering.
                let source_id = self
                    .online_usage_pending_source
                    .as_deref()
                    .unwrap_or(&self.online_usage_source);
                let label = online_sources
                    .iter()
                    .find(|(id, _, _)| id == source_id)
                    .map(|(_, label, _)| label.as_str())
                    .unwrap_or_default();
                let head = if en {
                    "Reading relay usage..."
                } else {
                    "正在读取中转站用量…"
                };
                if label.is_empty() {
                    head.to_owned()
                } else {
                    format!("{head} {label}")
                }
            } else if self.online_usage_source.is_empty() {
                if en {
                    "Select a relay above to read its usage."
                } else {
                    "请在上方选择一个中转站以查看其用量。"
                }
                .to_owned()
            } else if let Some(reason) =
                online_usage_reason(log["reason"].as_str().unwrap_or_default(), en)
            {
                reason.to_owned()
            } else if needle.is_empty() {
                if en {
                    "No log entries yet."
                } else {
                    "还没有日志条目。"
                }
                .to_owned()
            } else if en {
                "No log entries match the current view.".to_owned()
            } else {
                "当前视图没有匹配的日志条目。".to_owned()
            };
            if current_tab == "online-usage" {
                let area = ui.available_rect_before_wrap();
                let footer_height = Self::online_usage_pager_height(area.width()) + 10.;
                let empty_height = (area.height() - footer_height).max(80.);
                let mut empty_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_size(
                            area.min,
                            egui::vec2(area.width(), empty_height),
                        ))
                        .layout(ui.layout().clone()),
                );
                log_empty_surface(&mut empty_ui, &text, busy);
                ui.allocate_space(egui::vec2(area.width(), empty_height));
                ui.add_space(6.);
                self.online_usage_pager(ui, api);
            } else {
                log_empty_surface(ui, &text, busy);
            }
            return;
        }
        let rows = log["records"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if rows.is_empty() {
            log_empty_surface(
                ui,
                if needle.is_empty() {
                    if en {
                        "No log entries yet."
                    } else {
                        "还没有日志条目。"
                    }
                } else if en {
                    "No log entries match the current view."
                } else {
                    "当前视图没有匹配的日志条目。"
                },
                false,
            );
            return;
        }
        let tab_key = TABS[self.tab].0;
        if mobile {
            let pager_height = if current_tab == "online-usage" {
                Self::online_usage_pager_height(ui.available_width()) + 4.
            } else {
                0.
            };
            let row_height = ui.available_height() - pager_height;
            let mut list_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(egui::Rect::from_min_size(
                        ui.cursor().min,
                        egui::vec2(ui.available_width(), row_height.max(80.)),
                    ))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            let list = self.mobile_log_rows(&mut list_ui, rows, tab_key, labels[self.tab], en);
            self.maybe_load_older_logs(api, &log, current_tab, now, &list);
            if current_tab == "online-usage" {
                ui.add_space(4.);
                self.online_usage_pager(ui, api);
            }
            return;
        }
        let signature = (tab_key, en, ui.available_width().to_bits());
        let declared = log_columns(tab_key, en, rows);
        // A new snapshot drops the cell cache. Columns the reader dragged out
        // keep their width across polls, so a layout that is still in force
        // only widens the columns whose new cells it would otherwise cut and
        // never narrows one because the newest rows are short; a tab change, a
        // resize or a new column fits the table afresh.
        if self.log_layout_signature != Some(signature)
            || declared.len() != self.log_layout_columns.len()
        {
            self.log_layout_columns = fit_log_columns(ui, declared, rows, en);
            self.log_layout_signature = Some(signature);
        } else if self.log_cells.is_none() {
            let detail_base = declared
                .iter()
                .find(|column| column.2.starts_with("detail"))
                .map(|column| column.1);
            let fitted = fit_log_columns(ui, declared, rows, en);
            let available = (ui.available_width() - 2.).max(0.);
            let mut others = 0.;
            for (current, (_, width, _)) in self.log_layout_columns.iter_mut().zip(&fitted) {
                if !current.2.starts_with("detail") {
                    current.1 = current.1.max(*width);
                    others += current.1;
                }
            }
            // The detail column keeps taking the room the others leave.
            if let (Some(detail), Some(base)) = (
                self.log_layout_columns
                    .iter_mut()
                    .find(|column| column.2.starts_with("detail")),
                detail_base,
            ) {
                detail.1 = (available - others).max(base);
            }
        }
        let mut cells = self
            .log_cells
            .take()
            .unwrap_or_else(|| egui::cache::FrameCache::new(LogCellComputer(log.clone())));
        let mut columns = self.log_layout_columns.clone();
        for (_, width, field) in &mut columns {
            if let Some(stored) = self.log_column_widths.get(&(tab_key, *field)) {
                *width = *stored;
            }
        }
        let mut total_width: f32 = columns.iter().map(|column| column.1).sum();
        let pager_height = if current_tab == "online-usage" {
            Self::online_usage_pager_height(ui.available_width()) + 4.
        } else {
            0.
        };
        let table_height = (ui.available_height() - pager_height).max(180.);
        let tokens = ui.tokens();
        kit::table_frame(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::horizontal()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .id_salt(("logs-table-horizontal", TABS[self.tab].0))
                .max_height(table_height - 2.)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.;
                    ui.set_min_width(total_width);
                    let header_rect = kit::table_header(
                        ui,
                        total_width,
                        columns.iter().map(|&(label, width, _)| (label, width)),
                    );
                    let mut x = header_rect.left();
                    let mut resize = None;
                    for (index, (_, width, field)) in columns.iter().enumerate() {
                        x += width;
                        if index + 1 < columns.len()
                            && let Some(delta) = log_column_resize(
                                ui,
                                x,
                                header_rect,
                                ui.id().with(("logs-column-resize", tab_key, *field)),
                            )
                            && delta != 0.
                        {
                            resize = Some((index, (*width + delta).max(40.)));
                        }
                    }
                    if let Some((index, new_width)) = resize {
                        let field = columns[index].2;
                        self.log_column_widths.insert((tab_key, field), new_width);
                        columns[index].1 = new_width;
                        self.log_layout_columns = columns.clone();
                        total_width = columns.iter().map(|column| column.1).sum();
                        ui.ctx().request_repaint();
                    }
                    let table_output = crate::scroll::PersistentVertical::new()
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .id_salt(("logs-table", TABS[self.tab].0))
                        .max_height((table_height - TABLE_HEADER_HEIGHT - 2.).max(80.))
                        .auto_shrink([false, false])
                        .show_rows(ui, TABLE_ROW_HEIGHT, rows.len(), |ui, visible| {
                            ui.set_min_width(total_width);
                            for row_index in visible {
                                let index = rows.len() - 1 - row_index;
                                let row = &rows[index];
                                let selected = self.log_selected == Some(row_index);
                                let (rect, response) = ui.allocate_exact_size(
                                    egui::vec2(total_width, TABLE_ROW_HEIGHT),
                                    egui::Sense::click(),
                                );
                                if !ui.is_rect_visible(rect) {
                                    continue;
                                }
                                response.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::SelectableLabel,
                                        response.enabled(),
                                        selected,
                                        log_table_label(
                                            row,
                                            current_tab,
                                            labels[self.tab],
                                            row_index,
                                            en,
                                        ),
                                    )
                                });
                                kit::row_background(
                                    ui,
                                    &response,
                                    kit::RowSelection::single(selected),
                                    false,
                                );
                                let pointer = response.hover_pos();
                                let mut tip = None;
                                let mut x = rect.left();
                                for (column_index, (_, width, field)) in columns.iter().enumerate()
                                {
                                    let cell = egui::Rect::from_min_size(
                                        egui::pos2(x, rect.top()),
                                        egui::vec2(*width, TABLE_ROW_HEIGHT),
                                    );
                                    if !ui.is_rect_visible(cell) {
                                        x += width;
                                        continue;
                                    }
                                    let text = cells.get((index, *field, en));
                                    let color = if matches!(
                                        *field,
                                        "status"
                                            | "request_status"
                                            | "online_status"
                                            | "recovery_status"
                                    ) && is_error_status(text)
                                    {
                                        tokens.destructive
                                    } else if selected {
                                        crate::providers::table_selected_ink(ui, true)
                                    } else {
                                        tokens.foreground
                                    };
                                    let galley = log_cell_galley(ui, text.clone(), *width, color);
                                    let clipped = galley.elided;
                                    let top = cell.center().y - galley.size().y / 2.;
                                    ui.painter()
                                        .with_clip_rect(cell.shrink2(egui::vec2(6., 0.)))
                                        .galley(egui::pos2(cell.left() + 8., top), galley, color);
                                    if pointer.is_some_and(|pos| cell.contains(pos)) {
                                        let declared =
                                            log_cell_tooltip(row, current_tab, field, en);
                                        if !declared.is_empty() {
                                            tip = Some((column_index, declared));
                                        } else if clipped {
                                            tip = Some((column_index, text.clone()));
                                        }
                                    }
                                    x += width;
                                }
                                if let Some((column_index, text)) = tip {
                                    egui::Tooltip::always_open(
                                        ui.ctx().clone(),
                                        ui.layer_id(),
                                        egui::Id::new((
                                            "log-cell-tooltip",
                                            TABS[self.tab].0,
                                            row_index,
                                            column_index,
                                        )),
                                        egui::PopupAnchor::Pointer,
                                    )
                                    .gap(6.0)
                                    .show(|ui| {
                                        ui.label(text);
                                    });
                                }
                                if response.clicked() {
                                    self.log_selected = Some(row_index);
                                }
                                if response.double_clicked() || log_row_activated(&response) {
                                    self.log_selected = Some(row_index);
                                    self.show_log_detail_row(row.clone(), current_tab);
                                }
                                response.context_menu(|ui| {
                                    if ui
                                        .button(if en {
                                            "View original record"
                                        } else {
                                            "查看原始记录"
                                        })
                                        .clicked()
                                    {
                                        self.log_selected = Some(row_index);
                                        self.show_log_detail_row(row.clone(), current_tab);
                                        ui.close();
                                    }
                                });
                            }
                        });
                    self.maybe_load_older_logs(api, &log, current_tab, now, &table_output);
                });
            if current_tab == "online-usage" {
                ui.add_space(4.);
                self.online_usage_pager(ui, api);
            }
        });
        cells.evict_cache();
        self.log_cells = Some(cells);
    }

    fn maybe_load_older_logs(
        &mut self,
        api: &mut Api,
        log: &Value,
        tab: &str,
        now: f64,
        list: &egui::scroll_area::ScrollAreaOutput<()>,
    ) {
        // Older pages append below the visible rows without moving the viewport.
        if tab == "requests"
            && log["has_older"] == true
            && self.logs_control_pending.is_none()
            && self.logs_id.is_none()
            && self.logs_older_retry_at.is_none_or(|at| now >= at)
            && log["page_rows"].as_u64().unwrap_or(0) < log["limit"].as_u64().unwrap_or(u64::MAX)
            && requests_at_end(
                list.state.offset.y,
                list.inner_rect.height(),
                list.content_size.y,
            )
        {
            self.control_logs(api, tab, "logs.load_older", json!({}));
        }
    }

    fn mobile_log_rows(
        &mut self,
        ui: &mut egui::Ui,
        rows: &[Value],
        tab: &'static str,
        section: &str,
        en: bool,
    ) -> egui::scroll_area::ScrollAreaOutput<()> {
        let row_height = crate::mobile::TARGET + 8.;
        kit::table_frame(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            crate::scroll::PersistentVertical::new()
                .id_salt(("mobile-activity-log", tab))
                .min_scrolled_height(0.)
                .auto_shrink([false, false])
                .show_rows(ui, row_height, rows.len(), |ui, visible| {
                    for index in visible {
                        let row = &rows[rows.len() - 1 - index];
                        let selected = self.log_selected == Some(index);
                        let selection = kit::RowSelection::single(selected);
                        let (time, subject, status) = log_summary(row, tab, en);
                        // On phones a tap opens this record, so there is no hidden
                        // horizontal detail column or separate selection gesture.
                        let (rect, response) = kit::table_row(
                            ui,
                            row_height,
                            selection,
                            log_row_label(section, index, &[&time, &subject, &status]),
                        );
                        if !ui.is_rect_visible(rect) {
                            continue;
                        }
                        let tokens = ui.tokens();
                        let ink = crate::providers::table_selected_ink(ui, selected);
                        let muted = if selected {
                            ink
                        } else {
                            tokens.muted_foreground
                        };
                        let title = if subject.trim().is_empty() {
                            format!("{section} {}", index + 1)
                        } else {
                            subject
                        };
                        let mut text = rect.shrink2(egui::vec2(12., 6.));
                        // Keep the disclosure glyph clear of the floating scroller.
                        text.max.x -= 23.;
                        let mut title_rect = text;
                        title_rect.max.y = text.center().y;
                        kit::truncated_line(ui, title_rect, &title, crate::medium_font(14.), ink);
                        let mut meta = text;
                        meta.min.y = title_rect.bottom();
                        let status_ink = if !selected && is_error_status(&status) {
                            tokens.destructive
                        } else {
                            muted
                        };
                        if !status.is_empty() && !time.is_empty() {
                            let split = meta.left() + meta.width() * 0.48;
                            let mut time_rect = meta;
                            time_rect.max.x = split;
                            kit::truncated_line(
                                ui,
                                time_rect,
                                &time,
                                egui::FontId::proportional(12.),
                                muted,
                            );
                            meta.min.x = split + 6.;
                            kit::aligned_line(
                                ui,
                                meta,
                                &status,
                                egui::FontId::proportional(12.),
                                status_ink,
                                egui::Align::RIGHT,
                            );
                        } else if !status.is_empty() {
                            kit::truncated_line(
                                ui,
                                meta,
                                &status,
                                egui::FontId::proportional(12.),
                                status_ink,
                            );
                        } else {
                            kit::truncated_line(
                                ui,
                                meta,
                                &time,
                                egui::FontId::proportional(12.),
                                muted,
                            );
                        }
                        shadcn_egui::components::icon::paint_icon(
                            ui.painter(),
                            egui::Rect::from_center_size(
                                rect.right_center() - egui::vec2(19., 0.),
                                egui::Vec2::splat(16.),
                            ),
                            &shadcn_egui::icons::lucide::CHEVRON_RIGHT,
                            muted,
                            1.8,
                        );
                        if response.clicked() {
                            self.log_selected = Some(index);
                            self.show_log_detail_row(row.clone(), tab);
                        }
                    }
                })
        })
    }

    fn online_usage_pager_height(width: f32) -> f32 {
        if width < kit::WorkspaceLayout::SPLIT_WIDTH {
            60.
        } else {
            30.
        }
    }

    fn online_usage_pager(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let Some(log) = self.log.clone().filter(|log| !log.is_null()) else {
            return;
        };
        let en = api.english();
        let ink = ui.tokens().muted_foreground;
        let row = egui::Layout::left_to_right(egui::Align::Center);
        let width = ui.available_width();
        let page = log["page"].as_u64().unwrap_or(1).max(1);
        let page_count = log["page_count"].as_u64().unwrap_or(1).max(page);
        let page_rows = log["page_rows"].as_u64().unwrap_or(300).max(1);
        let remaining = log["remaining"].as_u64().unwrap_or(0);
        let pending = self.online_usage_pending_action;
        // An ordinary background poll can be superseded by a page change.
        let enabled = self.online_usage_pending_source.is_none()
            && pending.is_none()
            && self.logs_control_pending.is_none();
        let stacked = Self::online_usage_pager_height(width) > 30.;
        let sizes = [50_u64, 100, 200, 300, 500, 1000];
        let labels = sizes.map(|n| {
            if en {
                format!("{n} per page")
            } else {
                format!("每页 {n} 条")
            }
        });
        let mut selected = sizes
            .iter()
            .position(|size| *size == page_rows)
            .unwrap_or(3);
        let summary = |ui: &mut egui::Ui| {
            ui.spacing_mut().item_spacing.x = 6.;
            if kit::select(
                ui,
                "online-usage-page-rows",
                &mut selected,
                &labels.each_ref().map(String::as_str),
                122.,
                enabled,
                crate::PAGER_SELECT_SIZE,
            ) {
                Some((
                    "logs.set_page_rows",
                    json!({"rows_per_page":sizes[selected]}),
                ))
            } else {
                None
            }
        };
        let mut pager = |ui: &mut egui::Ui| {
            use shadcn_egui::icons::lucide;
            ui.spacing_mut().item_spacing.x = 4.;
            let mut change = None;
            let mut jump = None;
            let total = format!("/ {page_count}");
            let total_width = ui
                .painter()
                .layout_no_wrap(total.clone(), egui::FontId::proportional(12.), ink)
                .size()
                .x
                .min((ui.available_width() - 176.).max(18.));
            // Reserve the four 24 pt navigation buttons and five gaps.
            ui.add_space(((ui.available_width() - 116. - 56. - total_width) * 0.5).max(0.));
            for (action, label, icon, available) in [
                (
                    "logs.first_page",
                    if en { "First page" } else { "首页" },
                    &lucide::CHEVRONS_LEFT,
                    page > 1,
                ),
                (
                    "logs.previous_page",
                    if en { "Previous page" } else { "上一页" },
                    &lucide::CHEVRON_LEFT,
                    page > 1,
                ),
                (
                    "logs.next_page",
                    if en { "Next page" } else { "下一页" },
                    &lucide::CHEVRON_RIGHT,
                    remaining > 0,
                ),
                (
                    "logs.last_page",
                    if en { "Last page" } else { "末页" },
                    &lucide::CHEVRONS_RIGHT,
                    page < page_count,
                ),
            ] {
                if action == "logs.next_page" {
                    let field = native_text_field(
                        ui,
                        "online-usage-page",
                        &mut self.online_usage_page_draft,
                        56.,
                        enabled && page_count > 1,
                        "",
                    );
                    kit::tooltip(ui, &field, if en { "Go to page" } else { "跳转到页码" });
                    if field.lost_focus() && enabled {
                        let target = self
                            .online_usage_page_draft
                            .trim()
                            .parse::<f64>()
                            .ok()
                            .filter(|v| v.is_finite() && *v >= 1.)
                            .map(|v| (v.round() as u64).clamp(1, page_count))
                            .unwrap_or(page);
                        self.online_usage_page_draft = target.to_string();
                        if target != page {
                            jump = Some(("logs.goto_page", json!({"page":target})));
                        }
                    }
                    kit::value_label(
                        ui,
                        RichText::new(&total).size(12.).color(ink),
                        total_width + 1.,
                        24.,
                    );
                }
                let busy = pending == Some(action)
                    || (action == "logs.next_page" && pending == Some("logs.load_more"));
                if kit::busy_tool_button(ui, icon, label, enabled && available, busy).clicked() {
                    change = Some((action, json!({})));
                }
            }
            change.or(jump)
        };
        let change = if stacked {
            ui.spacing_mut().item_spacing.y = 0.;
            let size = egui::vec2(width, 30.);
            let rows = ui.allocate_ui_with_layout(size, row, summary).inner;
            let nav = ui.allocate_ui_with_layout(size, row, pager).inner;
            rows.or(nav)
        } else {
            ui.horizontal_centered(|ui| {
                let rows = ui
                    .allocate_ui_with_layout(egui::vec2(width - 270., 30.), row, summary)
                    .inner;
                let nav = pager(ui);
                rows.or(nav)
            })
            .inner
        };
        if let Some((action, payload)) = change {
            self.control_logs(api, "online-usage", action, payload);
        }
    }

    fn route_trace_log(&mut self, ui: &mut egui::Ui, requests: &[RouteTraceRequest], en: bool) {
        if requests.is_empty() {
            log_empty_surface(
                ui,
                if self.filter.trim().is_empty() {
                    if en {
                        "No log entries yet."
                    } else {
                        "还没有日志条目。"
                    }
                } else if en {
                    "No log entries match the current view."
                } else {
                    "当前视图没有匹配的日志条目。"
                },
                false,
            );
            return;
        }
        if self
            .log_selected
            .is_some_and(|selected| selected >= requests.len())
        {
            self.log_selected = None;
        }
        let selected_index = self.log_selected.unwrap_or(0);
        self.log_selected = Some(selected_index);
        let tokens = ui.tokens();
        log_workspace(ui, "route-trace", |ui, panes| {
            ui.allocate_ui_with_layout(
                panes.list,
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    egui::Frame::NONE
                        .fill(tokens.background)
                        .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            ui.visuals_mut().clip_rect_margin = 0.;
                            ui.spacing_mut().item_spacing.y = 0.;
                            let sidebar = crate::scroll::PersistentVertical::new()
                                .id_salt("route-trace-sidebar")
                                .max_height(panes.list.y - 2.)
                                .auto_shrink([false, false])
                                .show_rows(ui, 72., requests.len(), |ui, visible| {
                                    for index in visible {
                                        let request = &requests[index];
                                        let selected = index == selected_index;
                                        let (rect, response) = ui.allocate_exact_size(
                                            egui::vec2(ui.available_width(), 72.),
                                            egui::Sense::click(),
                                        );
                                        if !ui.is_rect_visible(rect) {
                                            continue;
                                        }
                                        if selected {
                                            ui.painter().rect_filled(
                                                rect,
                                                0.,
                                                crate::providers::table_selected_fill(ui),
                                            );
                                        } else if response.hovered() {
                                            ui.painter().rect_filled(rect, 0., tokens.muted);
                                        }
                                        ui.painter().hline(
                                            rect.x_range(),
                                            rect.bottom(),
                                            egui::Stroke::new(1.0_f32, tokens.border),
                                        );
                                        let model = if request.model.is_empty() {
                                            if en { "N/A" } else { "不适用" }
                                        } else {
                                            request.model.as_str()
                                        };
                                        let time = if request.time.is_empty() {
                                            if en { "N/A" } else { "不适用" }
                                        } else {
                                            request.time.as_str()
                                        };
                                        let summary = if request.route_summary.is_empty() {
                                            if en {
                                                "No upstream route"
                                            } else {
                                                "未选择上游路由"
                                            }
                                        } else {
                                            request.route_summary.as_str()
                                        };
                                        let ink = if selected {
                                            crate::providers::table_selected_ink(ui, true)
                                        } else {
                                            tokens.foreground
                                        };
                                        let muted = if selected {
                                            crate::providers::table_selected_ink(ui, true)
                                        } else {
                                            tokens.muted_foreground
                                        };
                                        let inset = rect.shrink2(egui::vec2(12., 0.));
                                        let clip = ui.painter().with_clip_rect(inset);
                                        // Model and time share the first line;
                                        // the route and the outcome follow, each
                                        // on one line that ends in an ellipsis
                                        // where it does not fit.
                                        let clock = single_line_galley(
                                            ui,
                                            time,
                                            11.,
                                            muted,
                                            inset.width() * 0.48,
                                        );
                                        let clock_pos = egui::pos2(
                                            inset.right() - clock.size().x,
                                            inset.top() + 10.,
                                        );
                                        clip.galley(clock_pos, clock, muted);
                                        let name = egui::Rect::from_min_max(
                                            inset.left_top() + egui::vec2(0., 7.),
                                            egui::pos2(clock_pos.x - 6., inset.top() + 27.),
                                        );
                                        if kit::truncated_line(
                                            ui,
                                            name,
                                            model,
                                            crate::medium_font(13.),
                                            ink,
                                        ) {
                                            kit::tooltip(ui, &response, model);
                                        }
                                        if response.has_focus() {
                                            kit::focus_ring(ui, rect, 2.);
                                        }
                                        let route = single_line_galley(
                                            ui,
                                            summary,
                                            12.,
                                            muted,
                                            inset.width(),
                                        );
                                        clip.galley(
                                            rect.left_top() + egui::vec2(12., 31.),
                                            route,
                                            muted,
                                        );
                                        let outcome = trace_outcome_label(&request.outcome, en);
                                        response.widget_info(|| {
                                            egui::WidgetInfo::selected(
                                                egui::WidgetType::SelectableLabel,
                                                response.enabled(),
                                                selected,
                                                log_row_label(
                                                    if en { "Route trace" } else { "路由跟踪" },
                                                    index,
                                                    &[time, model, outcome],
                                                ),
                                            )
                                        });
                                        let outcome_ink = if selected {
                                            muted
                                        } else {
                                            trace_state_color(tokens, &request.outcome)
                                        };
                                        let outcome_galley = single_line_galley(
                                            ui,
                                            outcome,
                                            11.,
                                            outcome_ink,
                                            inset.width() - 14.,
                                        );
                                        let outcome_pos = rect.left_bottom() + egui::vec2(26., -9.);
                                        clip.galley(
                                            egui::pos2(
                                                outcome_pos.x,
                                                outcome_pos.y - outcome_galley.size().y,
                                            ),
                                            outcome_galley,
                                            outcome_ink,
                                        );
                                        ui.painter().circle_filled(
                                            egui::pos2(rect.left() + 16., rect.bottom() - 14.),
                                            3.,
                                            outcome_ink,
                                        );
                                        if response.clicked() {
                                            self.log_selected = Some(index);
                                            if log_row_activated(&response) {
                                                self.show_log_detail(
                                                    Value::Array(request.rows.clone()),
                                                    0,
                                                );
                                            }
                                        }
                                    }
                                });
                            if self.route_trace_scroll.observe_sidebar_scroll(
                                sidebar.state.offset,
                                ui.ctx().input(|input| input.time),
                            ) {
                                ui.ctx()
                                    .request_repaint_after(std::time::Duration::from_secs_f64(
                                        ROUTE_TRACE_SCROLL_IDLE_SECONDS,
                                    ));
                            }
                        });
                },
            );
            let request = &requests[selected_index];
            ui.allocate_ui_with_layout(
                panes.inspector,
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    egui::Frame::NONE
                        .fill(tokens.background)
                        .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                        .inner_margin(0.)
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            ui.visuals_mut().clip_rect_margin = 0.;
                            use shadcn_egui::components::label::Label;
                            let model = if request.model.is_empty() {
                                if en { "N/A" } else { "不适用" }
                            } else {
                                request.model.as_str()
                            };
                            let time = if request.time.is_empty() {
                                if en { "N/A" } else { "不适用" }
                            } else {
                                request.time.as_str()
                            };
                            // The request names itself, says when it ran and
                            // how it ended, and offers its original record.
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 20,
                                    right: 20,
                                    top: 16,
                                    bottom: 14,
                                })
                                .show(ui, |ui| {
                                    let original_label = if en {
                                        "Original Log Record"
                                    } else {
                                        "日志原文"
                                    };
                                    let mobile = crate::mobile::active(ui.ctx());
                                    let small = mobile || ui.available_width() < 430.;
                                    ui.horizontal(|ui| {
                                        let icon = &shadcn_egui::icons::lucide::FILE_TEXT;
                                        let original_button =
                                            kit::Button::secondary(original_label).icon(icon);
                                        let button_space = if mobile {
                                            crate::mobile::TARGET
                                        } else if small {
                                            kit::TOOL_SIZE
                                        } else {
                                            original_button.measured_width(ui)
                                        };
                                        let name_width = (ui.available_width()
                                            - button_space
                                            - ui.spacing().item_spacing.x)
                                            .max(0.);
                                        kit::value_label(
                                            ui,
                                            RichText::new(model).size(15.).semibold(),
                                            name_width,
                                            26.,
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let original = if mobile {
                                                    kit::touch_tool(ui, icon, original_label, true)
                                                } else if small {
                                                    kit::tool_button(ui, icon, original_label, true)
                                                } else {
                                                    original_button.width(button_space).show(ui)
                                                };
                                                if original.clicked() {
                                                    self.show_log_detail(
                                                        Value::Array(request.rows.clone()),
                                                        0,
                                                    );
                                                }
                                            },
                                        );
                                    });
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.;
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(time)
                                                    .size(12.)
                                                    .color(tokens.muted_foreground),
                                            )
                                            .truncate(),
                                        );
                                        let (dot, _) = ui.allocate_exact_size(
                                            egui::vec2(8., 12.),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().circle_filled(
                                            dot.center(),
                                            3.,
                                            trace_state_color(tokens, &request.outcome),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(trace_outcome_label(
                                                    &request.outcome,
                                                    en,
                                                ))
                                                .size(12.)
                                                .color(tokens.muted_foreground),
                                            )
                                            .truncate(),
                                        );
                                    });
                                });
                            ui.add(shadcn_egui::components::separator::Separator::new());
                            // The routes the request went through.
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 20,
                                    right: 20,
                                    top: 14,
                                    bottom: 14,
                                })
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.add(Label::new(if en {
                                            "Routes involved"
                                        } else {
                                            "参与线路"
                                        }));
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(if en {
                                                            format!(
                                                                "{} routes",
                                                                request.attempts.len()
                                                            )
                                                        } else {
                                                            format!(
                                                                "共 {} 条线路",
                                                                request.attempts.len()
                                                            )
                                                        })
                                                        .size(12.)
                                                        .color(tokens.muted_foreground),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    });
                                    let summary = if request.route_summary.is_empty() {
                                        if en {
                                            "No upstream route"
                                        } else {
                                            "未选择上游路由"
                                        }
                                    } else {
                                        request.route_summary.as_str()
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(summary)
                                                .size(12.)
                                                .color(tokens.muted_foreground),
                                        )
                                        .truncate()
                                        .selectable(true),
                                    );
                                });
                            ui.add(shadcn_egui::components::separator::Separator::new());
                            // The timeline: one step per route attempt, in a
                            // scroller of its own that never scrolls sideways.
                            let timeline = crate::scroll::PersistentVertical::new()
                                .id_salt("route-trace-timeline")
                                .max_height(ui.available_height().max(1.))
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    egui::Frame::NONE
                                        .inner_margin(egui::Margin {
                                            left: 20,
                                            right: 20,
                                            top: 16,
                                            bottom: 16,
                                        })
                                        .show(ui, |ui| {
                                            let empty = if en {
                                                "No details recorded."
                                            } else {
                                                "未记录详情。"
                                            };
                                            let mut nodes = vec![timeline_step(
                                                ui,
                                                "0",
                                                "start",
                                                if en { "Start" } else { "起点" },
                                                None,
                                                if en {
                                                    "Requested model"
                                                } else {
                                                    "请求模型"
                                                },
                                                model,
                                                "",
                                                empty,
                                            )];
                                            for (index, attempt) in
                                                request.attempts.iter().enumerate()
                                            {
                                                nodes.push(timeline_step(
                                                    ui,
                                                    &(index + 1).to_string(),
                                                    &attempt.state,
                                                    if en {
                                                        format!(
                                                            "Route {} of {}",
                                                            index + 1,
                                                            request.attempts.len()
                                                        )
                                                    } else {
                                                        format!(
                                                            "线路 {}/{}",
                                                            index + 1,
                                                            request.attempts.len()
                                                        )
                                                    },
                                                    Some(trace_attempt_label(&attempt.state, en)),
                                                    "",
                                                    &attempt.label,
                                                    &attempt.detail,
                                                    empty,
                                                ));
                                            }
                                            // The rail joins each node to the next,
                                            // whatever the height of the cards.
                                            for pair in nodes.windows(2) {
                                                ui.painter().line_segment(
                                                    [
                                                        egui::pos2(pair[0].x, pair[0].y + 10.),
                                                        egui::pos2(pair[1].x, pair[1].y - 10.),
                                                    ],
                                                    egui::Stroke::new(1.0_f32, tokens.border),
                                                );
                                            }
                                        });
                                });
                            if self.route_trace_scroll.observe_timeline_scroll(
                                timeline.state.offset,
                                ui.ctx().input(|input| input.time),
                            ) {
                                ui.ctx()
                                    .request_repaint_after(std::time::Duration::from_secs_f64(
                                        ROUTE_TRACE_SCROLL_IDLE_SECONDS,
                                    ));
                            }
                        });
                },
            );
        });
    }

    fn scheduled_tasks_log(&mut self, ui: &mut egui::Ui, log: &Value, en: bool) {
        let records = log["records"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if records.is_empty() {
            log_empty_surface(
                ui,
                if en {
                    "No scheduled tasks."
                } else {
                    "暂无定时任务。"
                },
                false,
            );
            return;
        }
        if self
            .log_selected
            .is_some_and(|index| index >= records.len())
        {
            self.log_selected = None;
        }
        let selected_index = self.log_selected.unwrap_or(0);
        self.log_selected = Some(selected_index);
        let now_ms = web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .map(|time| time.as_millis() as i64)
            .unwrap_or_default();
        let tokens = ui.tokens();
        let mobile = crate::mobile::active(ui.ctx());
        log_workspace(ui, "scheduled-tasks", |ui, panes| {
            ui.allocate_ui_with_layout(
                panes.list,
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    egui::Frame::NONE
                        .fill(tokens.background)
                        .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            ui.visuals_mut().clip_rect_margin = 0.;
                            ui.spacing_mut().item_spacing.y = 0.;
                            crate::scroll::PersistentVertical::new()
                                .id_salt("scheduled-task-sidebar")
                                .max_height(panes.list.y - 2.)
                                .auto_shrink([false, false])
                                .show_rows(ui, 52., records.len(), |ui, visible| {
                                    for index in visible {
                                        let record = &records[index];
                                        let selected = index == selected_index;
                                        let (rect, response) = ui.allocate_exact_size(
                                            egui::vec2(ui.available_width(), 52.),
                                            egui::Sense::click(),
                                        );
                                        let grid = if selected {
                                            crate::providers::table_selected_fill(ui)
                                        } else if response.hovered() {
                                            tokens.muted
                                        } else {
                                            tokens.background
                                        };
                                        ui.painter().rect_filled(rect, 0., grid);
                                        if !selected {
                                            ui.painter().hline(
                                                rect.x_range(),
                                                rect.bottom(),
                                                egui::Stroke::new(1.0_f32, tokens.border),
                                            );
                                        }
                                        let ink = if selected {
                                            crate::providers::table_selected_ink(ui, true)
                                        } else {
                                            tokens.foreground
                                        };
                                        let latest = &record["history"][0];
                                        let last = latest["started_at"]
                                            .as_str()
                                            .filter(|value| !value.is_empty())
                                            .map(|value| format_task_schedule_time(value, now_ms))
                                            .unwrap_or_else(|| {
                                                if en { "N/A" } else { "不适用" }.into()
                                            });
                                        let next = record["next_run_at"]
                                            .as_str()
                                            .filter(|value| !value.is_empty())
                                            .map(|value| format_task_schedule_time(value, now_ms))
                                            .unwrap_or_else(|| {
                                                if en { "N/A" } else { "不适用" }.into()
                                            });
                                        let task = scheduled_task_label(&record["id"], en);
                                        response.widget_info(|| {
                                            egui::WidgetInfo::selected(
                                                egui::WidgetType::SelectableLabel,
                                                response.enabled(),
                                                selected,
                                                log_row_label(
                                                    if en { "Task" } else { "定时任务" },
                                                    index,
                                                    &[&task, &last, &next],
                                                ),
                                            )
                                        });
                                        if response.has_focus() {
                                            kit::focus_ring(ui, rect, 2.);
                                        }
                                        ui.painter().text(
                                            rect.left_top() + egui::vec2(9., 8.),
                                            egui::Align2::LEFT_TOP,
                                            &task,
                                            egui::FontId::proportional(13.),
                                            ink,
                                        );
                                        ui.painter().text(
                                            rect.left_bottom() + egui::vec2(9., -8.),
                                            egui::Align2::LEFT_BOTTOM,
                                            if en {
                                                format!("Last {last} · Next {next}")
                                            } else {
                                                format!("上次 {last} · 下次 {next}")
                                            },
                                            egui::FontId::proportional(12.),
                                            ink,
                                        );
                                        if response.clicked() {
                                            if index != selected_index {
                                                self.log_run_selected = None;
                                            }
                                            self.log_selected = Some(index);
                                        }
                                    }
                                });
                        });
                },
            );
            // The task's detail view is its inspector; use the row activated
            // by pointer, Enter or Space this frame, not the previous task.
            let record = &records[self.log_selected.unwrap_or(selected_index)];
            let history = record["history"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if self
                .log_run_selected
                .is_some_and(|index| index >= history.len())
            {
                self.log_run_selected = None;
            }
            ui.allocate_ui_with_layout(
                panes.inspector,
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    egui::Frame::NONE
                        .fill(tokens.background)
                        .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            ui.visuals_mut().clip_rect_margin = 0.;
                            egui::Frame::NONE
                                .fill(tokens.background)
                                .inner_margin(egui::Margin {
                                    left: 24,
                                    right: 24,
                                    top: 12,
                                    bottom: 9,
                                })
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.add(egui::Label::new(
                                        RichText::new(scheduled_task_label(&record["id"], en))
                                            .size(crate::SOURCE_LIST_FONT_SIZE)
                                            .semibold(),
                                    ));
                                    ui.add_space(8.);
                                    let facts = [
                                        (
                                            if en { "Status" } else { "状态" },
                                            scheduled_state_label(
                                                record["state"].as_str().unwrap_or(""),
                                                en,
                                            ),
                                        ),
                                        (
                                            if en { "Interval" } else { "执行间隔" },
                                            record["interval_seconds"]
                                                .as_f64()
                                                .map(|seconds| scheduled_interval(seconds, en))
                                                .unwrap_or_else(|| {
                                                    if en { "N/A" } else { "不适用" }.into()
                                                }),
                                        ),
                                        (
                                            if record["running_since"].is_string() {
                                                if en { "Running Since" } else { "本次开始" }
                                            } else if en {
                                                "Next Run"
                                            } else {
                                                "下次执行"
                                            },
                                            record["running_since"]
                                                .as_str()
                                                .or_else(|| record["next_run_at"].as_str())
                                                .filter(|value| !value.is_empty())
                                                .map(format_log_time)
                                                .unwrap_or_else(|| {
                                                    if en { "N/A" } else { "不适用" }.into()
                                                }),
                                        ),
                                    ];
                                    let narrow = ui.available_width() < 360.;
                                    let fact_width = if narrow {
                                        ui.available_width()
                                    } else {
                                        (ui.available_width() - 16.) / 3.
                                    };
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.;
                                        for (index, (label, value)) in facts.into_iter().enumerate()
                                        {
                                            ui.allocate_ui_with_layout(
                                                egui::vec2(fact_width, 36.),
                                                egui::Layout::top_down(egui::Align::LEFT),
                                                |ui| {
                                                    ui.set_width(fact_width);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(label)
                                                                .size(12.)
                                                                .color(tokens.muted_foreground),
                                                        )
                                                        .truncate(),
                                                    );
                                                    let color = if index == 0
                                                        && record["state"] == "running"
                                                    {
                                                        tokens.primary
                                                    } else if index == 0
                                                        && record["state"] == "blocked"
                                                    {
                                                        crate::theme::WARNING
                                                    } else {
                                                        tokens.foreground
                                                    };
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(value)
                                                                .size(13.)
                                                                .color(color),
                                                        )
                                                        .truncate(),
                                                    );
                                                },
                                            );
                                        }
                                    });
                                });
                            let (divider, _) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), 1.),
                                egui::Sense::hover(),
                            );
                            ui.painter().rect_filled(divider, 0., tokens.border);
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 24,
                                    right: 24,
                                    top: 8,
                                    bottom: 8,
                                })
                                .show(ui, |ui| {
                                    ui.add(egui::Label::new(
                                        RichText::new(if en {
                                            "Recent Runs"
                                        } else {
                                            "近期执行记录"
                                        })
                                        .size(13.)
                                        .semibold(),
                                    ));
                                });
                            if history.is_empty() {
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin::symmetric(24, 12))
                                    .show(ui, |ui| {
                                        ui.weak(if en {
                                            "No runs recorded yet."
                                        } else {
                                            "暂无执行记录。"
                                        });
                                    });
                                return;
                            }
                            let show_counts = history.iter().any(|run| {
                                ["succeeded", "failed", "skipped"]
                                    .iter()
                                    .any(|key| run[*key].is_number())
                            });
                            let content_width = ui.available_width();
                            let inner_width = (content_width - 48.).max(0.);
                            let gap = 8.;
                            let time_width = 106.;
                            let result_width = if en { 80. } else { 58. };
                            let counts_width = if !show_counts {
                                0.
                            } else if en {
                                208.
                            } else {
                                130.
                            };
                            let compact = mobile
                                || inner_width
                                    < 2. * time_width + result_width + 3. * gap + counts_width;
                            let first_x = if compact { 14. } else { 24. };
                            let second_x = first_x + time_width + gap;
                            let result_x = second_x + time_width + gap;
                            let counts_x = result_x + result_width + gap;
                            if !compact {
                                let (header, _) = ui.allocate_exact_size(
                                    egui::vec2(content_width, 30.),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(header, 0., tokens.background);
                                ui.painter().hline(
                                    header.x_range(),
                                    header.top(),
                                    egui::Stroke::new(1.0_f32, tokens.border),
                                );
                                ui.painter().hline(
                                    header.x_range(),
                                    header.bottom(),
                                    egui::Stroke::new(1.0_f32, tokens.border),
                                );
                                let header_ink = tokens.muted_foreground;
                                let header_font = egui::FontId::proportional(12.);
                                ui.painter().text(
                                    header.left_center() + egui::vec2(first_x, 0.),
                                    egui::Align2::LEFT_CENTER,
                                    if en { "Started" } else { "开始时间" },
                                    header_font.clone(),
                                    header_ink,
                                );
                                ui.painter().text(
                                    header.left_center() + egui::vec2(second_x, 0.),
                                    egui::Align2::LEFT_CENTER,
                                    if en { "Finished" } else { "结束时间" },
                                    header_font.clone(),
                                    header_ink,
                                );
                                ui.painter().text(
                                    header.left_center() + egui::vec2(result_x, 0.),
                                    egui::Align2::LEFT_CENTER,
                                    if en { "Result" } else { "结果" },
                                    header_font.clone(),
                                    header_ink,
                                );
                                if show_counts {
                                    ui.painter().text(
                                        header.left_center() + egui::vec2(counts_x, 0.),
                                        egui::Align2::LEFT_CENTER,
                                        if en { "Counts" } else { "处理统计" },
                                        header_font,
                                        header_ink,
                                    );
                                }
                            }
                            let row_height = if !compact {
                                31.
                            } else if show_counts {
                                86.
                            } else {
                                68.
                            };
                            ui.spacing_mut().item_spacing.y = 0.;
                            crate::scroll::PersistentVertical::new()
                                .id_salt("scheduled-task-history")
                                .max_height(ui.available_height().max(1.))
                                .auto_shrink([false, false])
                                .show_rows(ui, row_height, history.len(), |ui, visible| {
                                    for run_index in visible {
                                        let run = &history[run_index];
                                        let selected_run = self.log_run_selected == Some(run_index);
                                        let (rect, response) = ui.allocate_exact_size(
                                            egui::vec2(ui.available_width(), row_height),
                                            egui::Sense::click(),
                                        );
                                        if selected_run {
                                            ui.painter().rect_filled(
                                                rect,
                                                0.,
                                                tokens.menu_active(),
                                            );
                                        } else if response.hovered() {
                                            ui.painter().rect_filled(rect, 0., tokens.muted);
                                        }
                                        ui.painter().hline(
                                            rect.x_range(),
                                            rect.bottom(),
                                            egui::Stroke::new(1.0_f32, tokens.border),
                                        );
                                        let started = format_log_time(
                                            run["started_at"].as_str().unwrap_or_default(),
                                        );
                                        let finished = format_log_time(
                                            run["finished_at"].as_str().unwrap_or_default(),
                                        );
                                        let outcome = match (run["outcome"].as_str(), en) {
                                            (Some("succeeded"), true) => "Succeeded",
                                            (Some("succeeded"), false) => "成功",
                                            (Some("partial"), true) => "Partial",
                                            (Some("partial"), false) => "部分成功",
                                            (Some("failed"), true) => "Failed",
                                            (Some("failed"), false) => "失败",
                                            (Some("skipped"), true) => "Skipped",
                                            (Some("skipped"), false) => "已跳过",
                                            (other, _) => other.unwrap_or("Unknown"),
                                        };
                                        let ink = if selected_run {
                                            tokens.menu_ink(true)
                                        } else {
                                            tokens.foreground
                                        };
                                        let outcome_ink = if selected_run {
                                            tokens.menu_ink(true)
                                        } else if run["outcome"] == "failed" {
                                            tokens.destructive
                                        } else if run["outcome"] == "partial" {
                                            crate::theme::WARNING
                                        } else if run["outcome"] == "skipped" {
                                            tokens.muted_foreground
                                        } else {
                                            ink
                                        };
                                        let cell =
                                            |x: f32, y: f32, width: f32, text: &str, color| {
                                                let line = egui::Rect::from_min_size(
                                                    rect.left_top() + egui::vec2(x, y - 10.),
                                                    egui::vec2(width, 20.),
                                                );
                                                kit::truncated_line(
                                                    ui,
                                                    line,
                                                    text,
                                                    egui::FontId::proportional(if compact {
                                                        12.
                                                    } else {
                                                        13.
                                                    }),
                                                    color,
                                                )
                                            };
                                        let full = rect.width() - 2. * first_x;
                                        if compact {
                                            cell(first_x, 15., full, outcome, outcome_ink);
                                            let from = if en { "Started" } else { "开始" };
                                            let to = if en { "Finished" } else { "结束" };
                                            cell(
                                                first_x,
                                                34.,
                                                full,
                                                &format!("{from}   {started}"),
                                                ink,
                                            );
                                            cell(
                                                first_x,
                                                52.,
                                                full,
                                                &format!("{to}   {finished}"),
                                                ink,
                                            );
                                        } else {
                                            cell(first_x, 15.5, time_width, &started, ink);
                                            cell(second_x, 15.5, time_width, &finished, ink);
                                            cell(
                                                result_x,
                                                15.5,
                                                result_width,
                                                outcome,
                                                outcome_ink,
                                            );
                                        }
                                        let mut hint = match (mobile, en) {
                                            (true, _) => String::new(),
                                            (false, true) => "Double-click or press Enter or Space to view the original record".to_owned(),
                                            (false, false) => "双击或按回车键、空格键查看原始记录".to_owned(),
                                        };
                                        if show_counts {
                                            let counts = ["succeeded", "failed", "skipped"]
                                                .into_iter()
                                                .filter_map(|key| {
                                                    run[key].as_u64().map(|count| {
                                                        if en {
                                                            match key {
                                                                "succeeded" => {
                                                                    format!("Succeeded: {count}")
                                                                }
                                                                "failed" => {
                                                                    format!("Failed: {count}")
                                                                }
                                                                _ => format!("Skipped: {count}"),
                                                            }
                                                        } else {
                                                            match key {
                                                                "succeeded" => {
                                                                    format!("成功 {count}")
                                                                }
                                                                "failed" => format!("失败 {count}"),
                                                                _ => format!("跳过 {count}"),
                                                            }
                                                        }
                                                    })
                                                })
                                                .collect::<Vec<_>>()
                                                .join(" · ");
                                            let (x, y, width) = if compact {
                                                (first_x, 70., full)
                                            } else {
                                                (counts_x, 15.5, inner_width + first_x - counts_x)
                                            };
                                            if cell(
                                                x,
                                                y,
                                                width,
                                                &counts,
                                                if selected_run {
                                                    ink
                                                } else {
                                                    tokens.muted_foreground
                                                },
                                            ) {
                                                hint = format!("{counts}\n{hint}");
                                            }
                                        }
                                        response.widget_info(|| {
                                            egui::WidgetInfo::selected(
                                                egui::WidgetType::SelectableLabel,
                                                response.enabled(),
                                                selected_run,
                                                log_row_label(if en { "Run" } else { "执行记录" }, run_index, &[&started, &finished, outcome]),
                                            )
                                        });
                                        if response.has_focus() {
                                            kit::focus_ring(ui, rect, 2.);
                                        }
                                        if response.clicked() {
                                            self.log_run_selected = Some(run_index);
                                        }
                                        if (mobile && response.clicked())
                                            || response.double_clicked()
                                            || log_row_activated(&response)
                                        {
                                            self.log_run_selected = Some(run_index);
                                            let failure_not_recorded = run["detail"].is_null()
                                                && run["issues"]
                                                    .as_array()
                                                    .is_none_or(Vec::is_empty)
                                                && (run["outcome"] == "failed"
                                                    || run["outcome"] == "partial"
                                                        && run["failed"]
                                                            .as_u64()
                                                            .unwrap_or_default()
                                                            != 0);
                                            let execution = if failure_not_recorded {
                                                let mut copy = run.clone();
                                                copy["detail"] = json!({
                                                    "note": if en {
                                                        "This run did not record a failure reason."
                                                    } else {
                                                        "这条执行记录没有保存失败原因。"
                                                    }
                                                });
                                                copy
                                            } else {
                                                run.clone()
                                            };
                                            self.show_log_detail(
                                                json!({
                                                    "task": {
                                                        "id": record["id"],
                                                        "name": scheduled_task_label(
                                                            &record["id"],
                                                            en
                                                        ),
                                                    },
                                                    "execution": execution,
                                                }),
                                                0,
                                            );
                                        }
                                        response.on_hover_text(hint);
                                    }
                                });
                        });
                },
            );
        });
    }

    /// Open the record viewer on `record`.
    fn show_log_detail(&mut self, record: Value, mode: u8) {
        self.log_detail = Some(record);
        self.log_detail_serial = self.log_detail_serial.wrapping_add(1);
        self.log_detail_mode = mode;
        self.log_detail_tab = None;
        self.log_detail_open = true;
    }

    fn show_log_detail_row(&mut self, record: Value, tab: &'static str) {
        self.show_log_detail(record, u8::from(tab == "online-usage"));
        self.log_detail_tab = Some(tab);
    }

    fn clear_log_detail(&mut self) {
        self.log_detail = None;
        self.log_detail_text = None;
        self.log_detail_mode = 0;
        self.log_detail_tab = None;
    }

    fn log_detail_window(&mut self, ctx: &egui::Context, en: bool) {
        if !self.log_detail_open {
            return;
        }
        if self.log_detail.is_none() {
            self.log_detail_open = false;
            return;
        }
        let title = if self.log_detail_mode == 1 {
            if en { "Usage Detail" } else { "用量详情" }
        } else if en {
            "Original Log Record"
        } else {
            "日志原文"
        };
        // Pretty-printing a record with hundreds of rows costs milliseconds;
        // do it once per record, mode and language, not on every repaint.
        let key = (self.log_detail_serial, self.log_detail_mode, en);
        if self.log_detail_text.as_ref().map(|(cached, _)| *cached) != Some(key) {
            let record = self
                .log_detail
                .as_ref()
                .expect("the record was just checked");
            let text = log_detail_text(record, self.log_detail_mode, self.log_detail_tab, en);
            self.log_detail_text = Some((key, std::sync::Arc::from(text)));
        }
        let text = self
            .log_detail_text
            .as_ref()
            .map(|(_, text)| std::sync::Arc::clone(text))
            .unwrap_or_default();
        let viewport_id = egui::ViewportId::from_hash_of("log-detail-viewport");
        let inner_size = if cfg!(target_os = "windows") {
            egui::Vec2::new(760., 520.)
        } else {
            egui::Vec2::new(760., 560.)
        };
        let builder = crate::providers::viewport::native_child_viewport(
            title,
            inner_size,
            if cfg!(target_os = "macos") {
                // NSWindow.minSize is the frame size (560 x 380); winit applies
                // the minimum to the area below the native title bar.
                egui::Vec2::new(560., 348.)
            } else {
                egui::Vec2::ZERO
            },
            true,
        );
        let mut viewport_close = false;
        let tokens = ctx.tokens();
        if ctx.embed_viewports() {
            let (_, closed) = crate::providers::viewport::web_dialog(
                ctx,
                egui::Id::new("log-record-window"),
                title,
                inner_size,
                |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(text.to_string()).monospace())
                            .selectable(true)
                            .wrap(),
                    );
                },
            );
            viewport_close = closed;
        } else {
            ctx.show_viewport_immediate(viewport_id, builder, |ctx, _| {
                record_child_viewport(ctx, viewport_id);
                viewport_close = ctx.input(|input| {
                    input.viewport().close_requested() || input.key_pressed(egui::Key::Escape)
                });
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(tokens.background))
                    .show_inside(ctx, |ui| {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::same(16))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(RichText::new(title).size(13.).semibold())
                                        .truncate(),
                                );
                                ui.add_space(12.);
                                let button_height = kit::BUTTON_HEIGHT;
                                let editor_height =
                                    (ui.available_height() - 14. - button_height).max(120.);
                                egui::Frame::NONE
                                    .fill(tokens.background)
                                    .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                                    .show(ui, |ui| {
                                        let inner_height = (editor_height - 2.).max(100.);
                                        ui.set_min_size(egui::Vec2::new(
                                            ui.available_width(),
                                            inner_height,
                                        ));
                                        ui.set_max_height(inner_height);
                                        egui::ScrollArea::both()
                                            .auto_shrink([false, false])
                                            .max_height(inner_height)
                                            .show(ui, |ui| {
                                                ui.add_space(8.);
                                                ui.horizontal(|ui| {
                                                    ui.add_space(8.);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(text.to_string())
                                                                .monospace(),
                                                        )
                                                        .selectable(true)
                                                        .wrap(),
                                                    );
                                                });
                                                ui.add_space(8.);
                                            });
                                    });
                                ui.add_space(14.);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let label = if en { "Close" } else { "关闭" };
                                        if kit::Button::secondary(label).show(ui).clicked() {
                                            viewport_close = true;
                                        }
                                    },
                                );
                            });
                    });
            });
        }
        let open = !viewport_close;
        self.log_detail_open = open;
        if !open {
            self.clear_log_detail();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn general_web_address_link(ui: &mut egui::Ui, address: &str) -> egui::Response {
    let ink = ui.tokens().primary;
    ui.add(
        egui::Label::new(RichText::new(address).size(13.).color(ink).underline())
            .sense(egui::Sense::click())
            .selectable(false),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn webdav_field(
    ui: &mut egui::Ui,
    label: &str,
    help: Option<&str>,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.;
        if ui.available_width() < 420. {
            if !label.is_empty() {
                ui.label(RichText::new(label).semibold());
            }
            ui.horizontal_wrapped(add_contents);
            if let Some(help) = help {
                ui.add(
                    egui::Label::new(
                        RichText::new(help)
                            .size(12.)
                            .color(ui.tokens().muted_foreground),
                    )
                    .wrap(),
                );
            }
            return;
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.;
            ui.add_space(8.);
            settings_label(ui, label);
            add_contents(ui);
        });
        if let Some(help) = help {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.;
                ui.add_space(142.);
                ui.add(
                    egui::Label::new(
                        RichText::new(help)
                            .size(12.)
                            .color(ui.tokens().muted_foreground),
                    )
                    .wrap(),
                );
            });
        }
    });
}

fn webdav_host(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let authority = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_owned()
}

fn webdav_failure_remedy(code: &str, en: bool) -> &'static str {
    match code {
        "webdav_sync_conflict" if en => {
            "Both sides changed the same thing, so it cannot be merged — open Settings, compare them, and keep one side"
        }
        "webdav_sync_conflict" => "两端改了同一处，无法自动合并，请在设置里比较后保留其中一侧",
        "webdav_sync_unsaved" if en => "Save or reload this Mac's changes, then sync again",
        "webdav_sync_unsaved" => "请先保存或重新加载本机的改动，再同步",
        "webdav_sync_incompatible" if en => {
            "The remote was written by an older version — the next sync keeps a copy and replaces it"
        }
        "webdav_sync_incompatible" => "远端文件由旧版本创建，下次同步会先另存一份再覆盖它",
        _ if en => "Connection failed — test the connection in Settings",
        _ => "连接失败，请在设置里测试连接",
    }
}

fn webdav_conflict_files(dav: &Value) -> Vec<(String, String, bool)> {
    dav["conflict"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| {
            let document = file["name"]
                .as_str()
                .or_else(|| file["document"].as_str())?;
            let label = match document {
                "disabled_models" => "config.disabled-models.yaml",
                "relay_accounts" => "relay-accounts.json",
                _ => "config.yaml",
            };
            Some((
                document.to_owned(),
                label.to_owned(),
                file["changed"] == true,
            ))
        })
        .collect()
}

fn webdav_conflict_language(document: &str) -> crate::assistant::EditorLanguage {
    if document == "relay_accounts" {
        crate::assistant::EditorLanguage::Json
    } else {
        crate::assistant::EditorLanguage::Yaml
    }
}

fn webdav_conflict_unavailable(en: bool) -> &'static str {
    if en {
        "The remote copy is no longer kept, so there is nothing to compare. You can still keep either side."
    } else {
        "远端的副本已不在，无法比较。仍可选择以哪一侧为准。"
    }
}

fn webdav_conflict_footer(
    en: bool,
    comparing: bool,
    syncing: bool,
    error: Option<&str>,
    has_texts: bool,
    recorded_at: &str,
) -> String {
    if comparing {
        return if en {
            "Reading both sides…"
        } else {
            "正在读取两侧…"
        }
        .into();
    }
    if syncing {
        return if en { "Syncing…" } else { "正在同步…" }.into();
    }
    if let Some(error) = error {
        return error.to_owned();
    }
    if !has_texts {
        return webdav_conflict_unavailable(en).into();
    }
    let legend = if en {
        "+ local only    − remote only"
    } else {
        "+ 只有本机有    − 只有远端有"
    };
    if recorded_at.trim().is_empty() {
        legend.into()
    } else {
        let time = format_action_timestamp(recorded_at);
        if en {
            format!("{legend}  ·  Compared at {time}")
        } else {
            format!("{legend}  ·  比较于 {time}")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConflictDiffKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConflictDiffRow {
    kind: ConflictDiffKind,
    remote_line: Option<usize>,
    local_line: Option<usize>,
    text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConflictDiffHunkKind {
    Added,
    Changed,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConflictDiffHunk {
    kind: ConflictDiffHunkKind,
    added: usize,
    changed: usize,
    deleted: usize,
    range: String,
    before: Vec<String>,
    after: Vec<String>,
}

fn webdav_conflict_hunks(rows: &[ConflictDiffRow]) -> Vec<ConflictDiffHunk> {
    let mut hunks = Vec::new();
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut before_start = None;
    let mut before_end = None;
    let mut after_start = None;
    let mut after_end = None;
    let flush = |hunks: &mut Vec<ConflictDiffHunk>,
                 before: &mut Vec<String>,
                 after: &mut Vec<String>,
                 before_start: &mut Option<usize>,
                 before_end: &mut Option<usize>,
                 after_start: &mut Option<usize>,
                 after_end: &mut Option<usize>| {
        if before.is_empty() && after.is_empty() {
            return;
        }
        let changed = before.len().min(after.len());
        let added = after.len().saturating_sub(before.len());
        let deleted = before.len().saturating_sub(after.len());
        let (first, last, kind) = if after.is_empty() {
            (
                before_start.unwrap_or(1),
                before_end.unwrap_or_else(|| before_start.unwrap_or(1)),
                ConflictDiffHunkKind::Deleted,
            )
        } else if before.is_empty() {
            (
                after_start.unwrap_or(1),
                after_end.unwrap_or_else(|| after_start.unwrap_or(1)),
                ConflictDiffHunkKind::Added,
            )
        } else {
            (
                after_start.unwrap_or(1),
                after_end.unwrap_or_else(|| after_start.unwrap_or(1)),
                ConflictDiffHunkKind::Changed,
            )
        };
        let range = if first == last {
            format!("L{first}")
        } else {
            format!("L{first}–L{last}")
        };
        hunks.push(ConflictDiffHunk {
            kind,
            added,
            changed,
            deleted,
            range,
            before: std::mem::take(before),
            after: std::mem::take(after),
        });
        *before_start = None;
        *before_end = None;
        *after_start = None;
        *after_end = None;
    };
    for row in rows {
        match row.kind {
            ConflictDiffKind::Context => flush(
                &mut hunks,
                &mut before,
                &mut after,
                &mut before_start,
                &mut before_end,
                &mut after_start,
                &mut after_end,
            ),
            ConflictDiffKind::Removed => {
                let line = row.remote_line.unwrap_or(1);
                before_start.get_or_insert(line);
                before_end = Some(line);
                before.push(row.text.clone());
            }
            ConflictDiffKind::Added => {
                let line = row.local_line.unwrap_or(1);
                after_start.get_or_insert(line);
                after_end = Some(line);
                after.push(row.text.clone());
            }
        }
    }
    flush(
        &mut hunks,
        &mut before,
        &mut after,
        &mut before_start,
        &mut before_end,
        &mut after_start,
        &mut after_end,
    );
    hunks
}

fn webdav_conflict_rows(local: &str, remote: &str) -> Vec<ConflictDiffRow> {
    // The remote copy is the baseline, matching the read-only Ace diff. Keep
    // common lines on both sides so an edit in the middle does not make the
    // whole tail look replaced. Preserve a trailing empty line as the editor
    // does, and normalize CRLF/CR before comparing.
    fn lines(text: &str) -> Vec<String> {
        text.replace("\r\n", "\n")
            .replace('\r', "\n")
            .split('\n')
            .map(str::to_owned)
            .collect()
    }
    #[derive(Clone, Copy)]
    enum Op {
        Equal,
        Delete,
        Insert,
    }
    let remote = lines(remote);
    let local = lines(local);
    let mut prefix = 0;
    while prefix < remote.len() && prefix < local.len() && remote[prefix] == local[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < remote.len().saturating_sub(prefix)
        && suffix < local.len().saturating_sub(prefix)
        && remote[remote.len() - suffix - 1] == local[local.len() - suffix - 1]
    {
        suffix += 1;
    }
    let remote_end = remote.len() - suffix;
    let local_end = local.len() - suffix;
    let before = &remote[prefix..remote_end];
    let after = &local[prefix..local_end];
    let mut operations = Vec::new();
    if before.len().saturating_mul(after.len()) > 1_000_000 {
        operations.extend(std::iter::repeat_n(Op::Delete, before.len()));
        operations.extend(std::iter::repeat_n(Op::Insert, after.len()));
    } else {
        let width = after.len() + 1;
        let mut lcs = vec![0_u32; (before.len() + 1) * width];
        for row in (0..before.len()).rev() {
            for column in (0..after.len()).rev() {
                lcs[row * width + column] = if before[row] == after[column] {
                    lcs[(row + 1) * width + column + 1] + 1
                } else {
                    lcs[(row + 1) * width + column].max(lcs[row * width + column + 1])
                };
            }
        }
        let (mut row, mut column) = (0, 0);
        while row < before.len() || column < after.len() {
            if row < before.len() && column < after.len() && before[row] == after[column] {
                operations.push(Op::Equal);
                row += 1;
                column += 1;
            } else if column < after.len()
                && (row == before.len()
                    || lcs[row * width + column + 1] >= lcs[(row + 1) * width + column])
            {
                operations.push(Op::Insert);
                column += 1;
            } else {
                operations.push(Op::Delete);
                row += 1;
            }
        }
    }
    let mut rows = Vec::new();
    for index in 0..prefix {
        rows.push(ConflictDiffRow {
            kind: ConflictDiffKind::Context,
            remote_line: Some(index + 1),
            local_line: Some(index + 1),
            text: remote[index].clone(),
        });
    }
    let (mut remote_index, mut local_index) = (prefix, prefix);
    for operation in operations {
        match operation {
            Op::Equal => {
                rows.push(ConflictDiffRow {
                    kind: ConflictDiffKind::Context,
                    remote_line: Some(remote_index + 1),
                    local_line: Some(local_index + 1),
                    text: remote[remote_index].clone(),
                });
                remote_index += 1;
                local_index += 1;
            }
            Op::Delete => {
                rows.push(ConflictDiffRow {
                    kind: ConflictDiffKind::Removed,
                    remote_line: Some(remote_index + 1),
                    local_line: None,
                    text: remote[remote_index].clone(),
                });
                remote_index += 1;
            }
            Op::Insert => {
                rows.push(ConflictDiffRow {
                    kind: ConflictDiffKind::Added,
                    remote_line: None,
                    local_line: Some(local_index + 1),
                    text: local[local_index].clone(),
                });
                local_index += 1;
            }
        }
    }
    for offset in 0..suffix {
        let remote_line = remote_end + offset;
        let local_line = local_end + offset;
        rows.push(ConflictDiffRow {
            kind: ConflictDiffKind::Context,
            remote_line: Some(remote_line + 1),
            local_line: Some(local_line + 1),
            text: remote[remote_line].clone(),
        });
    }
    rows
}

fn webdav_conflict_editor(
    ui: &mut egui::Ui,
    local: &str,
    remote: &str,
    language: crate::assistant::EditorLanguage,
    en: bool,
    document: &str,
    show_contents: bool,
) {
    let rows = webdav_conflict_rows(local, remote);
    let hunks = webdav_conflict_hunks(&rows);
    if !show_contents {
        webdav_conflict_summary(ui, &hunks, language, en, false);
        return;
    }
    let show_editor = |ui: &mut egui::Ui, height| {
        let mut text = local.to_owned();
        let editor_id = ui.make_persistent_id(("webdav-conflict-local-editor", document));
        let response =
            crate::assistant::code_editor_ui(ui, &mut text, language, editor_id, height, true);
        webdav_conflict_editor_menu(&response, editor_id, &text, en);
    };
    if ui.available_width() < 420. {
        show_editor(ui, 200.);
        webdav_conflict_summary(ui, &hunks, language, en, true);
        return;
    }
    ui.horizontal_top(|ui| {
        let width = ui.available_width();
        let summary_width = (width * 0.28).clamp(132., 184.);
        let editor_width = width - summary_width - ui.spacing().item_spacing.x;
        ui.allocate_ui_with_layout(
            egui::Vec2::new(editor_width, 390.),
            egui::Layout::top_down(egui::Align::Min),
            |ui| show_editor(ui, 390.),
        );
        ui.allocate_ui_with_layout(
            egui::Vec2::new(summary_width, 390.),
            egui::Layout::top_down(egui::Align::Min),
            |ui| webdav_conflict_summary(ui, &hunks, language, en, true),
        );
    });
}

/// The read-only conflict document keeps the original CodeEditorWeb
/// context menu: the same entry order and the menu semantics of the Ace
/// page. Copying still works in read-only; editing actions stay disabled.
fn webdav_conflict_editor_menu(
    response: &egui::Response,
    editor_id: egui::Id,
    text: &str,
    en: bool,
) {
    let labels = if en {
        ["Undo", "Redo", "Cut", "Copy", "Paste", "Select all"]
    } else {
        ["撤销", "重做", "剪切", "复制", "粘贴", "全选"]
    };
    response.context_menu(|ui| {
        ui.set_min_width(136.);
        let _ = ui.add_enabled(false, egui::Button::new(labels[0]));
        let _ = ui.add_enabled(false, egui::Button::new(labels[1]));
        ui.separator();
        let _ = ui.add_enabled(false, egui::Button::new(labels[2]));
        if ui.button(labels[3]).clicked() {
            let cursor = egui::TextEdit::load_state(ui.ctx(), editor_id)
                .and_then(|state| state.cursor.char_range())
                .unwrap_or_default();
            ui.ctx()
                .copy_text(crate::assistant::code_editor_copy_text(text, &cursor));
            ui.memory_mut(|memory| memory.request_focus(editor_id));
            ui.close();
        }
        let _ = ui.add_enabled(false, egui::Button::new(labels[4]));
        ui.separator();
        if ui.button(labels[5]).clicked() {
            let mut state = egui::TextEdit::load_state(ui.ctx(), editor_id).unwrap_or_default();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(text.chars().count()),
                )));
            state.store(ui.ctx(), editor_id);
            ui.memory_mut(|memory| memory.request_focus(editor_id));
            ui.close();
        }
    });
}

fn webdav_conflict_summary(
    ui: &mut egui::Ui,
    hunks: &[ConflictDiffHunk],
    language: crate::assistant::EditorLanguage,
    en: bool,
    show_contents: bool,
) {
    let added: usize = hunks.iter().map(|hunk| hunk.added).sum();
    let changed: usize = hunks.iter().map(|hunk| hunk.changed).sum();
    let deleted: usize = hunks.iter().map(|hunk| hunk.deleted).sum();
    let total = [(added, "+"), (changed, "~"), (deleted, "−")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, mark)| format!("{mark}{count}"))
        .collect::<Vec<_>>()
        .join(" ");
    let tokens = ui.tokens();
    egui::Frame::NONE
        .fill(tokens.background)
        .stroke(egui::Stroke::new(1_f32, tokens.input))
        .corner_radius(5.)
        .inner_margin(8.)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(if en { "Changes" } else { "变更" }).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(total).size(11.)).truncate());
                });
            });
            egui::Frame::NONE.show(ui, |ui| {
                crate::scroll::PersistentVertical::new()
                    .id_salt("webdav-conflict-summary")
                    .max_height(if ui.available_width() < 200. {
                        340.
                    } else {
                        180.
                    })
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 5.;
                        for hunk in hunks.iter().take(24) {
                            let (kind, accent, background) = match hunk.kind {
                                ConflictDiffHunkKind::Added => {
                                    ("+", tokens.success(), tokens.success_surface())
                                }
                                ConflictDiffHunkKind::Changed => {
                                    ("~", crate::theme::WARNING, tokens.warning_surface())
                                }
                                ConflictDiffHunkKind::Deleted => {
                                    ("−", tokens.destructive, tokens.destructive_surface())
                                }
                            };
                            egui::Frame::NONE.show(ui, |ui| {
                                ui.separator();
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{kind} {}",
                                            if hunk.kind == ConflictDiffHunkKind::Added {
                                                hunk.added
                                            } else if hunk.kind == ConflictDiffHunkKind::Deleted {
                                                hunk.deleted
                                            } else {
                                                hunk.changed
                                            }
                                        ))
                                        .strong()
                                        .color(accent)
                                        .size(11.),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&hunk.range)
                                                        .size(10.)
                                                        .color(tokens.muted_foreground),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                });
                                if show_contents && !hunk.before.is_empty() {
                                    egui::Frame::NONE
                                        .fill(tokens.destructive_surface())
                                        .inner_margin(egui::Margin::symmetric(5, 3))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            for line in hunk.before.iter().take(4) {
                                                let mut job = crate::assistant::syntax_layout_job(
                                                    &format!("− {line}"),
                                                    language,
                                                    ui.available_width(),
                                                );
                                                job.wrap.break_anywhere = true;
                                                ui.add(
                                                    egui::Label::new(job).wrap().selectable(true),
                                                );
                                            }
                                            if hunk.before.len() > 4 {
                                                ui.weak("…");
                                            }
                                        });
                                }
                                if show_contents && !hunk.after.is_empty() {
                                    egui::Frame::NONE
                                        .fill(background)
                                        .inner_margin(egui::Margin::symmetric(5, 3))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            for line in hunk.after.iter().take(4) {
                                                let mut job = crate::assistant::syntax_layout_job(
                                                    &format!("+ {line}"),
                                                    language,
                                                    ui.available_width(),
                                                );
                                                job.wrap.break_anywhere = true;
                                                ui.add(
                                                    egui::Label::new(job).wrap().selectable(true),
                                                );
                                            }
                                            if hunk.after.len() > 4 {
                                                ui.weak("…");
                                            }
                                        });
                                }
                            });
                        }
                        if hunks.len() > 24 {
                            ui.centered_and_justified(|ui| {
                                ui.weak("…");
                            });
                        }
                        if hunks.is_empty() {
                            ui.centered_and_justified(|ui| {
                                ui.weak(if en { "—" } else { "—" });
                            });
                        }
                    });
            });
        });
}

fn webdav_number_text(value: &Value, default: &str) -> String {
    match value {
        Value::String(text) if !text.trim().is_empty() => text.clone(),
        Value::String(_) | Value::Null => default.to_owned(),
        Value::Number(number) => number
            .as_i64()
            .map(|n| n.to_string())
            .or_else(|| number.as_f64().map(|n| n.to_string()))
            .unwrap_or_else(|| default.to_owned()),
        _ => default.to_owned(),
    }
}

fn webdav_number_error(raw: &str, min: u64, max: u64, en: bool) -> Option<String> {
    let text = raw.trim();
    let Ok(value) = text.parse::<u64>() else {
        return Some(if en {
            "Enter a whole number.".into()
        } else {
            "请输入整数。".into()
        });
    };
    if (min..=max).contains(&value) {
        None
    } else {
        Some(if en {
            format!("Enter a value from {min} to {max}.")
        } else {
            format!("请输入 {min} 到 {max} 之间的数值。")
        })
    }
}

#[derive(Clone)]
struct TraceAttempt {
    identity: String,
    label: String,
    state: String,
    detail: String,
    has_surface: bool,
}

#[derive(Clone)]
struct RouteTraceRequest {
    time: String,
    model: String,
    attempts: Vec<TraceAttempt>,
    rows: Vec<Value>,
    route_summary: String,
    outcome: String,
}

fn trace_attempt_label(state: &str, en: bool) -> &'static str {
    match state {
        "failed" => {
            if en {
                "Failed"
            } else {
                "失败"
            }
        }
        "not_used" => {
            if en {
                "Not used"
            } else {
                "未采用"
            }
        }
        "interrupted" => {
            if en {
                "Interrupted"
            } else {
                "已中断"
            }
        }
        "succeeded" => {
            if en {
                "Success"
            } else {
                "成功"
            }
        }
        "selected" => {
            if en {
                "Selected"
            } else {
                "已选中"
            }
        }
        _ => {
            if en {
                "Attempted"
            } else {
                "已尝试"
            }
        }
    }
}

fn trace_outcome_label(outcome: &str, en: bool) -> &'static str {
    match outcome {
        "failed" => {
            if en {
                "Route failed"
            } else {
                "路由失败"
            }
        }
        "interrupted" => {
            if en {
                "Interrupted"
            } else {
                "已中断"
            }
        }
        "succeeded" => {
            if en {
                "Success"
            } else {
                "成功"
            }
        }
        _ => {
            if en {
                "No outcome recorded"
            } else {
                "结果未记录"
            }
        }
    }
}

fn route_protocol_label(value: &str, en: bool) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.contains("responses") {
        "Responses".into()
    } else if normalized.contains("chat") {
        "Chat".into()
    } else if normalized.contains("messages") || normalized.contains("anthropic") {
        "Messages".into()
    } else if normalized.contains("image") {
        "Images".into()
    } else if value.trim().is_empty() {
        String::new()
    } else {
        format!("{} {}", if en { "Upstream" } else { "上游" }, value.trim())
    }
}

fn newest_log_rows(log: &Value) -> impl Iterator<Item = &Value> {
    log["records"].as_array().into_iter().flatten().rev()
}

fn route_trace_requests(log: &Value, en: bool) -> Vec<RouteTraceRequest> {
    let rows = log["records"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, (String, String, Vec<Value>)> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let time = format_log_time(&log_timestamp_raw(row));
        let mut model =
            first_log_value(row, &["public_model", "model_group", "model", "model_name"]);
        if model.is_empty() {
            model = first_log_value(row, &["upstream_model", "upstream_model_name"]);
        }
        let explicit = first_log_value(row, &["request_id", "requestId", "session_id"]);
        let explicit = if explicit.is_empty() {
            first_log_value(&row["session"], &["id"])
        } else {
            explicit
        };
        let key = if explicit.is_empty() {
            format!("row:{index}:{time}:{model}")
        } else {
            explicit
        };
        let entry = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            (time.clone(), model.clone(), Vec::new())
        });
        if entry.1.is_empty() && !model.is_empty() {
            entry.1.clone_from(&model);
        }
        if entry.0.is_empty() && !time.is_empty() {
            entry.0.clone_from(&time);
        }
        entry.2.push((*row).clone());
    }
    let mut output = Vec::new();
    for key in order {
        let Some((time, model, group_rows)) = groups.remove(&key) else {
            continue;
        };
        let mut attempts: Vec<TraceAttempt> = Vec::new();
        for row in group_rows.iter().rev() {
            let raw_event = first_log_value(row, &["event"]);
            let event_lower = raw_event.to_ascii_lowercase();
            if matches!(
                event_lower.as_str(),
                "concurrency_slot_release"
                    | "filter_deployments"
                    | "stream_hedge_start"
                    | "stream_hedge_won"
                    | "stream_hedge_error"
            ) {
                continue;
            }
            let fallback_provider = first_log_value(row, &["provider", "provider_id"]);
            let fallback_upstream = compact_upstream_model(&first_log_value(
                row,
                &["upstream_model", "upstream_model_name"],
            ));
            let fallback_model =
                first_log_value(row, &["public_model", "model_group", "model", "model_name"]);
            let explicit_route = row["route"]
                .as_object()
                .filter(|route| !route.is_empty())
                .map(|_| row["route"].clone());
            let legacy_flat = explicit_route.is_none()
                && row["failed_route"]
                    .as_object()
                    .is_none_or(|route| route.is_empty())
                && ["provider", "upstream_model", "protocol"]
                    .iter()
                    .any(|field| !row[*field].is_null());
            let route = explicit_route.unwrap_or_else(|| {
                if legacy_flat {
                    let mut route = row.clone();
                    if route["surface"].is_null() && !route["protocol"].is_null() {
                        route["surface"] = route["protocol"].clone();
                    }
                    route
                } else {
                    Value::Null
                }
            });
            let route_identity = |route: &Value,
                                  fallback_provider: &str,
                                  fallback_upstream: &str,
                                  fallback_model: &str|
             -> (String, String, bool) {
                let Some(object) = route.as_object().filter(|object| !object.is_empty()) else {
                    return (String::new(), String::new(), false);
                };
                let _ = object;
                let provider = first_log_value(route, &["provider"]);
                let provider = if provider.is_empty() {
                    fallback_provider.to_owned()
                } else {
                    provider
                };
                let upstream = compact_upstream_model(&first_log_value(route, &["upstream_model"]));
                let upstream = if upstream.is_empty() {
                    fallback_upstream.to_owned()
                } else {
                    upstream
                };
                let public = first_log_value(route, &["public_model"]);
                let public = if public.is_empty() {
                    fallback_model.to_owned()
                } else {
                    public
                };
                let identity = [
                    provider,
                    if upstream.is_empty() {
                        public
                    } else {
                        upstream
                    },
                ]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" / ");
                if identity.is_empty() {
                    return (String::new(), String::new(), false);
                }
                let order = first_log_value(route, &["order"]);
                let base = if order.is_empty() {
                    identity
                } else if en {
                    format!("{identity} · Order {order}")
                } else {
                    format!("{identity} · 顺序 {order}")
                };
                let surface = first_log_value(route, &["surface"]);
                let suffix = if surface.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", route_protocol_label(&surface, en))
                };
                let has_surface = !suffix.is_empty();
                (
                    first_log_value(route, &["deployment_id"]).to_owned(),
                    format!("{base}{suffix}"),
                    has_surface,
                )
            };
            let (mut identity, mut label, mut has_surface) = route_identity(
                &route,
                &fallback_provider,
                &fallback_upstream,
                &fallback_model,
            );
            if identity.is_empty() {
                identity.clone_from(&label);
            }
            let failed_route = &row["failed_route"];
            let (mut failed_identity, mut failed_label, mut failed_has_surface) = route_identity(
                failed_route,
                &fallback_provider,
                &fallback_upstream,
                &fallback_model,
            );
            if failed_identity.is_empty() {
                failed_identity.clone_from(&failed_label);
            }
            let same_route =
                !failed_label.is_empty() && !label.is_empty() && identity == failed_identity;
            if !label.is_empty() && same_route && !failed_has_surface && !has_surface {
                let failed_surface = first_log_value(failed_route, &["surface"]);
                if !failed_surface.is_empty() {
                    failed_label =
                        format!("{label} · {}", route_protocol_label(&failed_surface, en));
                    failed_has_surface = true;
                }
            }
            if !label.is_empty() && same_route && !has_surface && failed_has_surface {
                label.clone_from(&failed_label);
                has_surface = true;
            }
            let raw_status = first_log_value(row, &["status", "result"]);
            let status_lower = raw_status.to_ascii_lowercase();
            let event_failed = event_lower.contains("error")
                || event_lower.contains("failed")
                || event_lower.contains("timeout");
            let failed = same_route
                || (failed_label.is_empty()
                    && (!row["error"].is_null() || status_lower == "error" || event_failed));
            let route_state = |failed: bool| -> &'static str {
                if matches!(status_lower.as_str(), "not_used" | "interrupted") {
                    if status_lower == "not_used" {
                        "not_used"
                    } else {
                        "interrupted"
                    }
                } else if failed {
                    "failed"
                } else if raw_event == "deployment_success" {
                    "succeeded"
                } else if raw_event == "selected_deployment" {
                    "selected"
                } else {
                    "attempted"
                }
            };
            let mut detail = if raw_event == "deployment_success" {
                String::new()
            } else {
                row_log_detail(row, "route-trace", en)
            };
            let reason = first_log_value(row, &["reason"]);
            if !reason.is_empty() {
                let reason_label = route_reason_label(&reason, en);
                if !detail.contains(&reason_label) {
                    if !detail.is_empty() {
                        detail.push_str(" | ");
                    }
                    detail.push_str(&reason_label);
                }
            }
            let mut push_attempt = |identity: String,
                                    label: String,
                                    state: &str,
                                    detail: String,
                                    has_surface: bool| {
                if label.is_empty() {
                    return;
                }
                if let Some(existing) = attempts
                    .iter_mut()
                    .find(|attempt| attempt.identity == identity)
                {
                    if state != "attempted"
                        && !(existing.state == "succeeded" && state == "selected")
                    {
                        existing.state = state.to_owned();
                        existing.detail = detail;
                    }
                    if has_surface && !existing.has_surface {
                        existing.label = label;
                        existing.has_surface = true;
                    }
                } else {
                    attempts.push(TraceAttempt {
                        identity,
                        label,
                        state: state.to_owned(),
                        detail,
                        has_surface,
                    });
                }
            };
            if !label.is_empty() {
                push_attempt(
                    identity,
                    label.clone(),
                    route_state(failed),
                    detail.clone(),
                    has_surface,
                );
            }
            if !failed_label.is_empty() && (!label.is_empty() && !same_route || label.is_empty()) {
                push_attempt(
                    failed_identity,
                    failed_label,
                    route_state(true),
                    detail,
                    failed_has_surface,
                );
            }
        }
        if attempts.is_empty() {
            continue;
        }
        let outcome = if attempts.iter().any(|attempt| attempt.state == "succeeded") {
            "succeeded"
        } else if attempts
            .iter()
            .any(|attempt| attempt.state == "interrupted")
        {
            "interrupted"
        } else {
            let used: Vec<&TraceAttempt> = attempts
                .iter()
                .filter(|attempt| attempt.state != "not_used")
                .collect();
            if !used.is_empty() && used.iter().all(|attempt| attempt.state == "failed") {
                "failed"
            } else {
                "unknown"
            }
        };
        output.push(RouteTraceRequest {
            time,
            model,
            route_summary: attempts
                .iter()
                .map(|attempt| attempt.label.clone())
                .collect::<Vec<_>>()
                .join("  |  "),
            attempts,
            rows: group_rows,
            outcome: outcome.into(),
        });
    }
    output.reverse();
    output
}

fn route_trace_totals(log: &Value, en: bool, requests: usize) -> String {
    let events = log["records"].as_array().map_or(0, Vec::len);
    if en {
        format!("Requests: {requests} · Trace events: {events}")
    } else {
        format!("{requests} 个请求 · {events} 条跟踪事件")
    }
}

/// One line of text that ends in an ellipsis where it does not fit `width`.
fn single_line_galley(
    ui: &egui::Ui,
    text: &str,
    size: f32,
    color: egui::Color32,
    width: f32,
) -> std::sync::Arc<egui::text::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        egui::FontId::proportional(size),
        color,
    );
    job.wrap = egui::text::TextWrapping {
        max_width: width.max(0.),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.painter().layout_job(job)
}

/// The colour a trace state is marked with: the node of a timeline step and
/// the outcome of a request.
fn trace_state_color(tokens: crate::theme::Tokens, state: &str) -> egui::Color32 {
    match state {
        "selected" => tokens.primary,
        "succeeded" => tokens.success(),
        "failed" => tokens.destructive,
        _ => tokens.muted_foreground,
    }
}

/// One step of a route trace: a numbered node on a rail, and a card that
/// names the step, states how it ended and gives what is known about it.
/// The card takes the width the pane has and wraps its text.
#[allow(clippy::too_many_arguments)]
fn timeline_step(
    ui: &mut egui::Ui,
    node: &str,
    state: &str,
    title: impl AsRef<str>,
    status: Option<&str>,
    caption: &str,
    label: &str,
    detail: &str,
    empty: &str,
) -> egui::Pos2 {
    use shadcn_egui::components::icon::paint_icon;
    use shadcn_egui::icons::lucide;
    let title = title.as_ref();
    let tokens = ui.tokens();
    let (node_fill, node_ink) = match state {
        "start" => (tokens.muted, tokens.muted_foreground),
        "selected" => (tokens.primary, tokens.primary_foreground),
        "succeeded" => (tokens.success(), tokens.primary_foreground),
        "failed" => (tokens.destructive, tokens.destructive_foreground),
        _ => (tokens.muted, tokens.muted_foreground),
    };
    let row = ui
        .horizontal_top(|ui| {
            let (rail, _) = ui.allocate_exact_size(egui::vec2(24., 24.), egui::Sense::hover());
            let center = rail.center();
            ui.add_space(12.);
            egui::Frame::NONE
                .fill(tokens.background)
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    if state == "selected" {
                        tokens.primary
                    } else {
                        tokens.border
                    },
                ))
                .corner_radius(8.)
                .inner_margin(egui::Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    // A frame keeps the layout of the row it sits in; the
                    // card stacks its own lines.
                    ui.vertical(|ui| {
                        ui.set_min_width((ui.available_width() - 2.).max(0.));
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(RichText::new(title).size(13.).semibold())
                                    .truncate(),
                            );
                            if let Some(status) = status {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // Right to left: the label takes the
                                        // end of the row, the icon the place
                                        // before it.
                                        let icon = match state {
                                            "failed" => &lucide::X,
                                            "succeeded" => &lucide::CHECK,
                                            "selected" => &lucide::CIRCLE_CHECK,
                                            _ => &lucide::MINUS,
                                        };
                                        let (rect, _) = ui.allocate_exact_size(
                                            egui::vec2(14., 16.),
                                            egui::Sense::hover(),
                                        );
                                        paint_icon(
                                            ui.painter(),
                                            egui::Rect::from_center_size(
                                                rect.center(),
                                                egui::vec2(14., 14.),
                                            ),
                                            icon,
                                            trace_state_color(tokens, state),
                                            1.8,
                                        );
                                        ui.add_space(6.);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(status)
                                                    .size(12.)
                                                    .color(tokens.foreground),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                            }
                        });
                        if !caption.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(caption)
                                        .size(12.)
                                        .color(tokens.muted_foreground),
                                )
                                .wrap(),
                            );
                        }
                        if !label.is_empty() {
                            ui.add(egui::Label::new(RichText::new(label).size(13.)).wrap());
                        }
                        if !detail.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(detail)
                                        .size(12.)
                                        .color(tokens.muted_foreground),
                                )
                                .wrap(),
                            );
                        }
                        if caption.is_empty() && label.is_empty() && detail.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(empty)
                                        .size(12.)
                                        .color(tokens.muted_foreground),
                                )
                                .wrap(),
                            );
                        }
                    });
                });
            center
        })
        .inner;
    let center: egui::Pos2 = row;
    ui.painter().circle_filled(center, 10., node_fill);
    ui.painter().text(
        center,
        egui::Align2::CENTER_CENTER,
        node,
        crate::medium_font(11.),
        node_ink,
    );
    ui.add_space(12.);
    center
}

fn scheduled_task_label(id: &Value, en: bool) -> String {
    match id.as_str().unwrap_or_default() {
        "relay-login" if en => "Relay Session Checks".into(),
        "relay-login" => "中转站登录检查".into(),
        "relay-groups" if en => "Relay Group Sync".into(),
        "relay-groups" => "中转站自动分组".into(),
        "relay-negative-balance" if en => "Negative Balances".into(),
        "relay-negative-balance" => "欠费账号余额检查".into(),
        "relay-signed-in-balance" if en => "Signed-in Balances".into(),
        "relay-signed-in-balance" => "已登录账号余额检查".into(),
        "webdav-sync" if en => "WebDAV Sync".into(),
        "webdav-sync" => "WebDAV 同步".into(),
        "client-model-sync" if en => "Client Model Sync".into(),
        "client-model-sync" => "客户端模型同步".into(),
        "image-context-cleanup" if en => "Attachment Context Cleanup".into(),
        "image-context-cleanup" => "附件上下文清理".into(),
        "proxy-supervision" if en => "Proxy Supervision".into(),
        "proxy-supervision" => "代理服务监控".into(),
        other => other.to_owned(),
    }
}

fn scheduled_state_label(state: &str, en: bool) -> String {
    match (state, en) {
        ("running", true) => "Running".into(),
        ("running", false) => "执行中".into(),
        ("waiting", true) => "Scheduled".into(),
        ("waiting", false) => "等待执行".into(),
        ("idle", true) => "Idle".into(),
        ("idle", false) => "空闲".into(),
        ("blocked", true) => "Blocked".into(),
        ("blocked", false) => "暂不可执行".into(),
        (other, _) => other.into(),
    }
}

fn scheduled_interval(seconds: f64, en: bool) -> String {
    if seconds >= 3600. && (seconds % 3600.).abs() < 0.5 {
        if en {
            format!("{} h", (seconds / 3600.).round() as u64)
        } else {
            format!("{} 小时", (seconds / 3600.).round() as u64)
        }
    } else if seconds >= 60. && (seconds % 60.).abs() < 0.5 {
        if en {
            format!("{} min", (seconds / 60.).round() as u64)
        } else {
            format!("{} 分钟", (seconds / 60.).round() as u64)
        }
    } else {
        if en {
            format!("{} s", seconds.round() as u64)
        } else {
            format!("{} 秒", seconds.round() as u64)
        }
    }
}

fn local_day_start_ms(now_ms: i64) -> Option<i64> {
    let day = chrono::DateTime::from_timestamp_millis(now_ms)?
        .with_timezone(&chrono::Local)
        .date_naive();
    Some(
        day.and_hms_opt(0, 0, 0)?
            .and_local_timezone(chrono::Local)
            .earliest()?
            .timestamp_millis(),
    )
}

fn parse_log_time(raw: &str) -> Option<chrono::DateTime<chrono::Local>> {
    use chrono::{DateTime, Local, NaiveDateTime};
    let text = raw.trim();
    if let Ok(value) = text.parse::<f64>() {
        if !value.is_finite() {
            return None;
        }
        let ms = if value.abs() >= 100_000_000_000.0 {
            value
        } else {
            value * 1000.0
        };
        return DateTime::from_timestamp_millis(ms.floor() as i64).map(|t| t.with_timezone(&Local));
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(text).or_else(|_| {
        DateTime::parse_from_str(&text.replacen(' ', "T", 1), "%Y-%m-%dT%H:%M:%S%.f%z")
    }) {
        return Some(t.with_timezone(&Local));
    }
    let local =
        NaiveDateTime::parse_from_str(&text.replace('T', " "), "%Y-%m-%d %H:%M:%S%.f").ok()?;
    local.and_local_timezone(Local).earliest()
}

fn format_log_time(raw: &str) -> String {
    parse_log_time(raw)
        .map(|time| time.format("%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| raw.to_owned())
}

pub(crate) fn format_action_timestamp(raw: &str) -> String {
    let Some(time) = parse_log_time(raw) else {
        return raw.to_owned();
    };
    let format = if time.date_naive() == chrono::Local::now().date_naive() {
        "%H:%M"
    } else {
        "%m-%d %H:%M"
    };
    time.format(format).to_string()
}

fn format_task_schedule_time(raw: &str, now_ms: i64) -> String {
    let Some(time) = parse_log_time(raw) else {
        return raw.to_owned();
    };
    let today = chrono::DateTime::from_timestamp_millis(now_ms)
        .map(|t| t.with_timezone(&chrono::Local).date_naive());
    let format = if Some(time.date_naive()) == today {
        "%H:%M:%S"
    } else {
        "%m-%d %H:%M"
    };
    time.format(format).to_string()
}

fn parse_log_range_time(raw: &str, end: bool) -> Option<i64> {
    use chrono::{Local, NaiveDate, NaiveDateTime};
    let text = raw.trim().replace('T', " ");
    let local = if text.contains(' ') {
        NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S")
            .or_else(|_| NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M"))
            .ok()?
    } else {
        let date = NaiveDate::parse_from_str(&text, "%Y-%m-%d").ok()?;
        if end {
            date.and_hms_opt(23, 59, 59)?
        } else {
            date.and_hms_opt(0, 0, 0)?
        }
    };
    let times = local.and_local_timezone(Local);
    let selected = if end {
        times.latest()?
    } else {
        times.earliest()?
    };
    Some(selected.timestamp_millis())
}

fn compact_log_value(value: &Value) -> String {
    let raw = match value {
        Value::String(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::Array(values) => values
            .iter()
            .map(compact_log_value)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(_) => value.to_string(),
    };
    raw.trim().to_owned()
}

fn first_log_value(row: &Value, keys: &[&str]) -> String {
    keys.iter()
        .map(|key| compact_log_value(&row[*key]))
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

fn log_timestamp_raw(row: &Value) -> String {
    let value = first_log_value(
        row,
        &[
            "ts",
            "timestamp",
            "time",
            "created_at",
            "updated_at",
            "checked_at",
            "heartbeat_at",
            "started_at",
        ],
    );
    if !value.is_empty() {
        return value;
    }
    let Some(line) = row.as_str().map(str::trim_start) else {
        return String::new();
    };
    let line = line.strip_prefix("Updated ").unwrap_or(line);
    let candidate =
        if let Some((stamp, _)) = line.strip_prefix('[').and_then(|line| line.split_once(']')) {
            stamp
        } else if let Some(rest) = line.get(11..)
            && matches!(line.as_bytes().get(10), Some(b'T' | b' '))
        {
            &line[..11 + rest.find(char::is_whitespace).unwrap_or(rest.len())]
        } else {
            return String::new();
        };
    parse_log_time(candidate)
        .map(|_| candidate.to_owned())
        .unwrap_or_default()
}

fn compact_upstream_model(value: &str) -> String {
    value
        .split_once('/')
        .map(|(_, model)| model)
        .unwrap_or(value)
        .to_owned()
}

fn format_log_duration(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let Ok(milliseconds) = raw.parse::<f64>() else {
        return raw.to_owned();
    };
    if !milliseconds.is_finite() {
        return raw.to_owned();
    }
    if milliseconds > 0.0 && milliseconds < 100.0 {
        "<0.1".into()
    } else {
        format!("{:.1}", (milliseconds / 100.0).round() / 10.0)
    }
}

fn format_log_tokens(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let Ok(tokens) = raw.parse::<f64>() else {
        return raw.to_owned();
    };
    if !tokens.is_finite() {
        return raw.to_owned();
    }
    if tokens > 0.0 && tokens < 100.0 {
        "<0.1".into()
    } else {
        format!("{:.1}", (tokens / 100.0).round() / 10.0)
    }
}

fn format_log_cache_hit(cached: &str, input: &str, written: &str) -> String {
    let cached_tokens = cached.parse::<f64>().unwrap_or_default();
    if cached.is_empty() {
        let written_tokens = written.parse::<f64>().unwrap_or_default();
        return if !written.is_empty() && written_tokens > 0.0 {
            "0%".into()
        } else {
            "—".into()
        };
    }
    if cached_tokens <= 0.0 {
        return "0%".into();
    }
    let input_tokens = input.parse::<f64>().unwrap_or_default();
    if input.is_empty() || input_tokens <= 0.0 {
        return "—".into();
    }
    let share = (cached_tokens / input_tokens).clamp(0.0, 1.0);
    format!("{}%", (share * 100.0).round() as u64)
}

fn format_log_cost(raw: &str) -> String {
    let Ok(amount) = raw.parse::<f64>() else {
        return String::new();
    };
    if !amount.is_finite() {
        return String::new();
    }
    if amount <= 0.0 {
        return "$0".into();
    }
    if amount < 0.0001 {
        return "<$0.0001".into();
    }
    let decimals = if amount >= 100.0 {
        0
    } else if amount >= 10.0 {
        1
    } else {
        ((-amount.log10()).ceil() as usize + 2).min(6)
    };
    let mut formatted = format!("{amount:.decimals$}");
    if formatted.contains('.') {
        while formatted.ends_with('0') {
            formatted.pop();
        }
        if formatted.ends_with('.') {
            formatted.pop();
        }
    }
    format!("${formatted}")
}

/// Report the provider's generation rate from the first through the last
/// output-bearing event in its own stream. The request's total duration and
/// downstream visible-text TTFT include queueing and protocol filtering, so
/// mixing either with the provider's output-token count invents a rate.
fn format_log_token_speed(first_ms: &str, end_ms: &str, output_tokens: &str) -> String {
    let (Ok(first), Ok(end), Ok(output)) = (
        first_ms.parse::<f64>(),
        end_ms.parse::<f64>(),
        output_tokens.parse::<f64>(),
    ) else {
        return "—".into();
    };
    let generation = end - first;
    if first < 0.0 || !generation.is_finite() || generation <= 0.0 || output <= 0.0 {
        return "—".into();
    }
    let rate = output * 1000.0 / generation;
    // A harness that drains a completed upstream stream in one burst cannot
    // reveal a generation rate. Very small multi-token intervals produce the
    // same impossible reading as a buffered flush.
    if !rate.is_finite() || rate > 2000.0 {
        return "—".into();
    }
    if rate < 0.1 {
        "<0.1".into()
    } else {
        format!("{:.1}", (rate * 10.0).round() / 10.0)
    }
}

fn request_status_label(value: &str, en: bool) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "pending" | "sending" => {
            if en {
                "Awaiting response"
            } else {
                "等待响应"
            }
        }
        "stream" => {
            if en {
                "Receiving"
            } else {
                "接收中"
            }
        }
        "success" | "succeeded" => {
            if en {
                "Success"
            } else {
                "成功"
            }
        }
        "failure" | "failed" | "error" => {
            if en {
                "Failed"
            } else {
                "失败"
            }
        }
        "stuck" => {
            if en {
                "Timed out"
            } else {
                "已超时"
            }
        }
        "queued" => {
            if en {
                "Queued upstream"
            } else {
                "上游排队中"
            }
        }
        "aborted" => {
            if en {
                "Interrupted"
            } else {
                "已中断"
            }
        }
        _ => return value.to_owned(),
    }
    .to_owned()
}

struct RequestPresentation {
    status: String,
    failed: bool,
    aborted: bool,
    queued: bool,
}

fn request_presentation(row: &Value, en: bool) -> RequestPresentation {
    let mut raw = first_log_value(row, &["status", "result"])
        .trim()
        .to_ascii_lowercase();
    if raw.is_empty() && !row["error"].is_null() && row["error"] != "" {
        raw = "failure".into();
    }
    let active = matches!(raw.as_str(), "pending" | "sending" | "stream");
    let failed = matches!(raw.as_str(), "failure" | "failed" | "error" | "stuck");
    let reason = compact_log_value(&row["aborted"]["reason"]);
    let unused = raw == "aborted"
        && (reason == "head_hedge_lost"
            || reason.is_empty() && row["attempt_outcome"] == "hedge_loser");
    let unknown = reason == "stale" || reason == "no_terminal_callback";
    let queued = active && row["queue_wait"]["reason"] == "upstream-queued";
    let status = if unused {
        if en { "Not used" } else { "未采用" }.to_owned()
    } else if unknown {
        if en {
            "Unknown outcome"
        } else {
            "结果未知"
        }
        .to_owned()
    } else if queued {
        if en {
            "Queued upstream"
        } else {
            "上游排队中"
        }
        .to_owned()
    } else {
        request_status_label(&raw, en)
    };
    RequestPresentation {
        status,
        failed,
        aborted: raw == "aborted" && !unused,
        queued,
    }
}

fn recovery_status_label(value: &str, en: bool) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "waiting" => {
            if en {
                "Waiting"
            } else {
                "等待中"
            }
        }
        "polling" => {
            if en {
                "Polling"
            } else {
                "轮询中"
            }
        }
        "cooldown" => {
            if en {
                "Cooling down"
            } else {
                "冷却中"
            }
        }
        "success" | "succeeded" => {
            if en {
                "Succeeded"
            } else {
                "恢复成功"
            }
        }
        "failure" | "failed" | "error" => {
            if en {
                "Failed"
            } else {
                "恢复失败"
            }
        }
        "" => "",
        _ => {
            if en {
                "Other"
            } else {
                "其他"
            }
        }
    }
    .to_owned()
}

fn route_reason_label(value: &str, en: bool) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    if let Some(status) = normalized.strip_prefix("upstream-status-") {
        return if en {
            format!("Upstream {status}")
        } else {
            format!("上游 {status}")
        };
    }
    let translation = match normalized.as_str() {
        "upstream-stream-start-timeout" | "upstream_stream_start_timeout" => {
            ("Upstream first chunk timed out", "上游首字超时")
        }
        "upstream-stream-interrupted" | "upstream_stream_interrupted" => {
            ("Upstream stream cut short", "上游流式响应中断")
        }
        "upstream-network-connectivity" | "network" => {
            ("Upstream network connection failed", "上游网络连接失败")
        }
        "upstream-auth-or-balance" | "authentication" | "billing" => (
            "Upstream authentication or balance issue",
            "上游认证或余额异常",
        ),
        "rate_limit" | "rate-limit" => ("Rate limited", "触发限流"),
        "timeout" => ("Upstream timed out", "上游超时"),
        "context-size-refused" | "context_size_refused" => ("Context too long", "上下文过长"),
        "model-not-configured" | "model_not_configured" => ("Model not configured", "模型未配置"),
        "no-available-deployment" | "no_available_deployment" => {
            ("No route available", "暂无可用路由")
        }
        "local-gateway-auth-rejected" | "gateway_auth_rejected" | "local_gateway_auth" => (
            "The local gateway rejected the caller key",
            "本机网关拒绝密钥",
        ),
        "model-concurrency-limit" | "local_capacity" => (
            "This router's concurrency limit is full",
            "本机并发额度已满",
        ),
        "upstream-queued" | "upstream_queued" => ("Upstream requested a wait", "上游排队中"),
        "upstream-model-not-found" | "upstream_model_not_found" => {
            ("Upstream model not found", "上游未找到模型")
        }
        "upstream-model-unavailable" | "upstream_model_unavailable" => (
            "Upstream model temporarily unavailable",
            "上游模型暂时不可用",
        ),
        _ => ("Unknown reason", "未知原因"),
    };
    if en { translation.0 } else { translation.1 }.to_owned()
}

fn recovery_reason_label(value: &str, en: bool) -> String {
    let label = match value.trim() {
        "billing" => ("Billing or credit limit", "余额或额度不足"),
        "authentication" => ("Authentication rejected", "鉴权被拒绝"),
        "network" => ("Network connection failed", "网络连接失败"),
        "rate_limit" => ("Rate limited", "触发速率限制"),
        "request_size" => ("Request body too large", "请求体过大"),
        "local_capacity" => ("Local concurrency limit reached", "本机并发已满"),
        "local_gateway_auth" => ("This router rejected the key", "本机网关拒绝密钥"),
        "timeout" => ("Upstream timed out", "上游响应超时"),
        "upstream_channel_refused" => ("Station channel refused", "站点通道拒绝"),
        "upstream_model_unavailable" => {
            ("Upstream model temporarily unavailable", "上游模型暂不可用")
        }
        "upstream_queued" => ("Upstream requested a wait", "上游要求排队"),
        _ => ("Unknown reason", "原因未知"),
    };
    if en { label.0 } else { label.1 }.to_owned()
}

fn recovery_detail_label(value: &str, en: bool) -> String {
    fn seconds_suffix(value: &str) -> Option<&str> {
        value.strip_suffix('s').filter(|value| !value.is_empty())
    }
    value
        .split(" · ")
        .filter_map(|part| {
            if let Some(value) = part
                .strip_prefix("attempt=")
                .filter(|value| !value.is_empty())
            {
                Some(if en {
                    format!("Attempt {value}")
                } else {
                    format!("第 {value} 次尝试")
                })
            } else if let Some(value) = part.strip_prefix("timeout=").and_then(seconds_suffix) {
                Some(if en {
                    format!("Attempt budget {value}s")
                } else {
                    format!("本次尝试上限 {value} 秒")
                })
            } else if let Some(value) = part.strip_prefix("cooldown=").and_then(seconds_suffix) {
                Some(if en {
                    format!("Cooldown {value}s")
                } else {
                    format!("冷却 {value} 秒")
                })
            } else if let Some(value) = part.strip_prefix("failures=").filter(|value| {
                !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                Some(if en {
                    format!("{value} consecutive failed attempts")
                } else {
                    format!("连续 {value} 次尝试失败")
                })
            } else if let Some(value) = part.strip_prefix("retry=").and_then(seconds_suffix) {
                Some(if en {
                    format!("Poll interval {value}s")
                } else {
                    format!("轮询间隔 {value} 秒")
                })
            } else if let Some(value) = part
                .strip_prefix("reason=")
                .filter(|value| !value.is_empty())
            {
                Some(recovery_reason_label(value, en))
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

fn request_error_detail(value: &Value, en: bool) -> String {
    if !value.is_object() {
        return compact_log_value(value);
    }
    let reason = compact_log_value(&value["reason"]);
    let local = value["local"] == true;
    let timeout = matches!(
        reason.as_str(),
        "stream_start_timeout" | "stream_idle_timeout"
    );
    let http = if !local && !timeout {
        compact_log_value(&value["status_code"])
    } else {
        String::new()
    };
    let explanation = if !reason.is_empty() && reason != format!("upstream-status-{http}") {
        route_reason_label(&reason, en)
    } else {
        String::new()
    };
    let refusal = if local && explanation.is_empty() {
        if en {
            "Refused locally"
        } else {
            "本机拒绝"
        }
        .to_owned()
    } else {
        String::new()
    };
    let status_text = if http.is_empty() {
        String::new()
    } else {
        format!("HTTP {http}")
    };
    let fallback = if reason.is_empty() && !local {
        first_log_value(value, &["type", "code", "message"])
    } else {
        String::new()
    };
    [explanation, refusal, status_text, fallback]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn menu_action_label(value: &str, en: bool) -> String {
    let translation = match value.trim() {
        "open-general-settings" => ("General", "常规"),
        "open-providers-models" => ("Providers & Models", "供应商与模型"),
        "open-runtime-settings" => ("Runtime", "运行时"),
        "open-codex-settings" => ("External", "外部"),
        "open-claude-settings" => ("Claude Settings", "Claude 设置"),
        "open-relay-accounts" => ("Relay Accounts", "中转站账号"),
        "open-data-management" => ("Backup & Sync", "备份与同步"),
        "open-logs" => ("Tasks & Logs", "任务与日志"),
        "toggle-autostart" => ("Auto Start at Login", "登录时自动启动"),
        "service-start" => ("Start service", "启动服务"),
        "service-stop" => ("Stop service", "停止服务"),
        "service-restart" => ("Restart service", "重启服务"),
        "service-reload" => ("Reload service", "重载服务"),
        "service-health" => ("Check health", "检查健康状态"),
        "runtime.settings" => ("Runtime", "运行时"),
        "language.settings" => ("General", "常规"),
        "webdav.settings" | "webdav.sync" => ("Backup & Sync", "备份与同步"),
        "relay.login" | "relay.grouping" | "relay.balance" => ("Relay Accounts", "中转站账号"),
        "provider.secret" | "probe" => ("Providers & Models", "供应商与模型"),
        "service" => ("Service", "服务"),
        other if other.starts_with("open-logs?tab=") => ("Tasks & Logs", "任务与日志"),
        other => return other.to_owned(),
    };
    if en { translation.0 } else { translation.1 }.to_owned()
}

fn row_tokens(row: &Value) -> String {
    let usage = &row["usage"];
    let mut prompt = first_log_value(usage, &["input_tokens", "prompt_tokens"]);
    if prompt.is_empty() {
        prompt = first_log_value(row, &["input_tokens", "prompt_tokens"]);
    }
    let mut completion = first_log_value(usage, &["output_tokens", "completion_tokens"]);
    if completion.is_empty() {
        completion = first_log_value(row, &["output_tokens", "completion_tokens"]);
    }
    if !prompt.is_empty() && !completion.is_empty() {
        let prompt_value = format_log_tokens(&prompt);
        let completion_value = format_log_tokens(&completion);
        return format!("{} / {}", prompt_value, completion_value);
    }
    let mut total = first_log_value(usage, &["total_tokens"]);
    if total.is_empty() {
        total = first_log_value(row, &["total_tokens"]);
    }
    format_log_tokens(&total)
}

fn online_row_tokens(row: &Value) -> String {
    let prompt = compact_log_value(&row["prompt_tokens"]);
    let completion = compact_log_value(&row["completion_tokens"]);
    if !prompt.is_empty() || !completion.is_empty() {
        let prompt = format_log_tokens(&prompt);
        let completion = format_log_tokens(&completion);
        return format!(
            "{} / {}",
            if prompt.is_empty() { "0" } else { &prompt },
            if completion.is_empty() {
                "0"
            } else {
                &completion
            }
        );
    }
    format_log_tokens(&compact_log_value(&row["total_tokens"]))
}

fn online_source(row: &Value, en: bool) -> String {
    let value = compact_log_value(&row["source_label"]);
    if value.is_empty() {
        if en {
            "Online usage source"
        } else {
            "在线用量来源"
        }
        .to_owned()
    } else {
        value
    }
}

fn row_cache_values(row: &Value) -> (String, String, String) {
    let usage = &row["usage"];
    let mut cached = first_log_value(
        usage,
        &["cache_read_tokens", "cached_tokens", "cache_hit_tokens"],
    );
    if cached.is_empty() {
        cached = first_log_value(row, &["cache_read_tokens", "cached_tokens", "cache_tokens"]);
    }
    let mut written = first_log_value(usage, &["cache_write_tokens"]);
    if written.is_empty() {
        written = first_log_value(row, &["cache_write_tokens"]);
    }
    let mut prompt = first_log_value(usage, &["input_tokens", "prompt_tokens"]);
    if prompt.is_empty() {
        prompt = first_log_value(row, &["input_tokens", "prompt_tokens"]);
    }
    (cached, prompt, written)
}

fn row_cache_usage_reported(row: &Value) -> bool {
    [&row["usage"], row].into_iter().any(|source| {
        [
            "cache_read_tokens",
            "cached_tokens",
            "cache_hit_tokens",
            "cache_write_tokens",
            "cache_creation_tokens",
            "cache_creation_input_tokens",
            "cache_tokens",
        ]
        .iter()
        .any(|key| source.get(*key).is_some())
    })
}

fn cache_cell(row: &Value) -> String {
    let status = first_log_value(row, &["status", "result"]).to_ascii_lowercase();
    if matches!(status.as_str(), "pending" | "sending" | "stream") {
        return String::new();
    }
    if !row_cache_usage_reported(row) {
        return "—".into();
    }
    let (cached, prompt, written) = row_cache_values(row);
    format_log_cache_hit(&cached, &prompt, &written)
}

fn online_usage_reason(reason: &str, en: bool) -> Option<&'static str> {
    match reason.trim() {
        "config_unreadable" => Some(if en {
            "The relay configuration could not be read."
        } else {
            "无法读取中转站配置。"
        }),
        "unknown_source" => Some(if en {
            "That relay is no longer configured."
        } else {
            "该中转站已不在配置中。"
        }),
        "no_credential" => Some(if en {
            "This relay exposes no readable credential for usage."
        } else {
            "该中转站没有可用于读取用量的凭据。"
        }),
        "unsupported" => Some(if en {
            "This relay offers no usage-log endpoint."
        } else {
            "该中转站未提供用量日志接口。"
        }),
        "login_expired" => Some(if en {
            "Your login to this relay has expired. Sign in again to read its usage."
        } else {
            "该中转站的登录已过期，请重新登录后再读取用量。"
        }),
        "no_rows" => Some(if en {
            "This relay reported no recent usage."
        } else {
            "该中转站没有近期用量记录。"
        }),
        "unavailable" => Some(if en {
            "Relay usage is unavailable."
        } else {
            "中转站用量不可用。"
        }),
        _ => None,
    }
}

fn online_usage_detail(row: &Value, en: bool) -> String {
    let source = compact_log_value(&row["source_label"]);
    let source = if source.is_empty() {
        if en {
            "Online usage source"
        } else {
            "在线用量来源"
        }
        .to_owned()
    } else {
        source
    };
    let account = compact_log_value(&row["source_account"]);
    let family = compact_log_value(&row["source_family"]);
    let model = compact_log_value(&row["model"]);
    let status = request_status_label(&first_log_value(row, &["status"]), en);
    let tokens = online_row_tokens(row);
    let cache_read = first_log_value(row, &["cache_read_tokens", "cache_tokens"]);
    let cache_write = first_log_value(row, &["cache_write_tokens"]);
    let cost = format_log_cost(&first_log_value(row, &["cost"]));
    let fields = [
        (if en { "SOURCE" } else { "来源" }, source),
        (if en { "ACCOUNT" } else { "账号" }, account),
        (if en { "TYPE" } else { "类型" }, family),
        (if en { "Public model" } else { "公开模型" }, model),
        (if en { "STATUS" } else { "状态" }, status),
        (if en { "TOKENS" } else { "令牌数" }, tokens),
        (
            if en { "INPUT TOKENS" } else { "输入令牌" },
            first_log_value(row, &["prompt_tokens"]),
        ),
        (
            if en { "OUTPUT TOKENS" } else { "输出令牌" },
            first_log_value(row, &["completion_tokens"]),
        ),
        (if en { "CACHE READ" } else { "缓存读取" }, cache_read),
        (if en { "CACHE WRITE" } else { "缓存写入" }, cache_write),
        (
            if en { "CHANNEL" } else { "渠道" },
            first_log_value(row, &["channel"]),
        ),
        (
            if en { "GROUP" } else { "分组" },
            first_log_value(row, &["group"]),
        ),
        (
            if en { "KEY" } else { "密钥" },
            first_log_value(row, &["key_name"]),
        ),
        (
            if en { "TIME (s)" } else { "耗时(s)" },
            compact_log_value(&row["duration"]),
        ),
        (if en { "COST" } else { "消耗" }, cost),
    ];
    let mut parts: Vec<String> = fields
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(label, value)| format!("{label}: {value}"))
        .collect();
    let detail = first_log_value(row, &["detail"]);
    if !detail.is_empty() {
        parts.insert(0, detail);
    }
    parts.join("\n")
}

fn log_detail_text(record: &Value, mode: u8, tab: Option<&str>, en: bool) -> String {
    if mode == 1 {
        return online_usage_detail(record, en);
    }
    let raw = if let Some(rows) = record.as_array() {
        rows.iter()
            .map(|row| serde_json::to_string_pretty(row).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        serde_json::to_string_pretty(record).unwrap_or_default()
    };
    let summary = match tab {
        Some("requests") => log_cell(record, "detail", en),
        Some("service") => log_cell(record, "detail_service", en),
        Some("recovery") => log_cell(record, "detail_recovery", en),
        _ => String::new(),
    };
    if summary.is_empty() {
        raw
    } else if en {
        format!("DETAIL: {summary}\n\nOriginal log record:\n{raw}")
    } else {
        format!("详情：{summary}\n\n日志原文：\n{raw}")
    }
}

fn row_log_detail(row: &Value, tab: &str, en: bool) -> String {
    if tab == "online-usage" {
        return online_usage_detail(row, en).replace('\n', " | ");
    }
    if tab == "service" {
        return first_log_value(row, &["detail", "message", "error", "reason"]);
    }
    let presentation = (tab == "requests").then(|| request_presentation(row, en));
    let mut details = Vec::new();
    if presentation.as_ref().is_none_or(|request| request.aborted)
        && let Some(aborted) = row.get("aborted").filter(|value| value.is_object())
    {
        let reason = compact_log_value(&aborted["reason"]);
        let label = match reason.as_str() {
            "no_terminal_callback" => ("No final status reported", "未收到结束状态"),
            "service_restart" => ("Service restarted", "服务已重启"),
            "worker_reload" => ("Worker restarted", "工作进程已重启"),
            "stale" => ("No recent progress updates", "长时间未收到进度更新"),
            "client_disconnect" => ("Client disconnected", "客户端已断开连接"),
            _ => ("", ""),
        };
        let label = if en { label.0 } else { label.1 };
        if !label.is_empty() {
            let settled_at = if matches!(reason.as_str(), "service_restart" | "worker_reload") {
                aborted["settled_at"]
                    .as_str()
                    .map(format_log_time)
                    .filter(|value| !value.is_empty())
                    .map(|value| format!(" · {value}"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            details.push(format!("{label}{settled_at}"));
        }
    }
    let error_value = &row["error"];
    let error_applies = presentation.as_ref().is_none_or(|request| request.failed);
    let error_detail = (error_applies && !error_value.is_null() && error_value != "")
        .then(|| request_error_detail(error_value, en))
        .filter(|detail| !detail.is_empty());
    if let Some(translated) = &error_detail {
        details.push(translated.clone());
    }
    let direct = first_log_value(row, &["detail", "message"]);
    if error_detail.is_none() && !direct.is_empty() && (tab != "recovery" || row["error"].is_null())
    {
        let direct = if tab == "recovery" {
            recovery_detail_label(&direct, en)
        } else {
            direct
        };
        if !direct.is_empty() {
            details.push(direct);
        }
    }
    if let Some(request) = &presentation {
        if row["stream"] == false && row["upstream_stream"] == true {
            details.push(
                match (row["upstream_format"].as_str(), en) {
                    (Some("sse"), true) => "Client JSON · upstream SSE",
                    (Some("sse"), false) => "客户端非流式 · 上游返回 SSE",
                    (Some("json"), true) => "Requested a stream · upstream returned JSON",
                    (Some("json"), false) => "已请求流式 · 上游返回 JSON",
                    (_, true) => "Client JSON · requested upstream stream",
                    (_, false) => "客户端非流式 · 已向上游请求流式",
                }
                .into(),
            );
        }
        if row["call_type"] == "count_tokens" {
            details.push(if en { "Token count" } else { "令牌计数" }.into());
        }
        if request.status == if en { "Not used" } else { "未采用" } {
            details.push(
                if en {
                    "Another route responded first"
                } else {
                    "另一条线路先响应"
                }
                .into(),
            );
        }
        let outcome = txt(row, "attempt_outcome");
        if row["internal_attempt"] == "head_hedge"
            || matches!(outcome, "hedge_winner" | "hedge_in_flight")
        {
            details.push(if en { "Parallel route" } else { "并行线路" }.into());
        } else if row["dispatch_mode"] == "fallback"
            || matches!(outcome, "fallback_winner" | "fallback_in_flight")
        {
            details.push(if en { "Backup route" } else { "备用线路" }.into());
        } else if row["dispatch_mode"] == "recovery" {
            details.push(
                if en {
                    "Recovery attempt"
                } else {
                    "恢复重试"
                }
                .into(),
            );
        } else if row["hedge_target"] == true {
            details.push(if en { "Original route" } else { "原线路" }.into());
        }
        if matches!(
            first_log_value(row, &["status", "result"]).as_str(),
            "pending" | "sending" | "stream"
        ) && row["parallel_attempt_active"] == true
        {
            details.push(
                if en {
                    "Both routes are active"
                } else {
                    "两条线路并行中"
                }
                .into(),
            );
        }
        let wait = if request.queued {
            row["queue_wait"]["retry_after_seconds"].as_f64()
        } else if request.failed {
            row["error"]["retry_after_seconds"].as_f64()
        } else {
            None
        };
        if let Some(wait) = wait {
            let wait = if wait.fract() == 0.0 {
                format!("{}", wait as i64)
            } else {
                format!("{wait}")
            };
            details.push(if en {
                format!("Upstream suggested waiting {wait}s")
            } else {
                format!("上游建议等待 {wait} 秒")
            });
        }
        if matches!(
            row["late_callback"]["status"].as_str(),
            Some("success" | "succeeded")
        ) {
            details.push(
                if en {
                    "Late success callback ignored"
                } else {
                    "已忽略迟到的成功回调"
                }
                .into(),
            );
        }
    } else {
        if let Some(mode) = row["dispatch_mode"].as_str() {
            let label = match (mode, en) {
                ("fallback", true) => "Backup route",
                ("fallback", false) => "备用线路",
                ("recovery", true) => "Recovery attempt",
                ("recovery", false) => "恢复重试",
                _ => "",
            };
            if !label.is_empty() {
                details.push(label.to_owned());
            }
        }
        if row["internal_attempt"] == "head_hedge" {
            details.push(if en { "Parallel route" } else { "并行线路" }.into());
        } else if row["hedge_target"] == true {
            details.push(if en { "Original route" } else { "原线路" }.into());
        }
        if row["parallel_attempt_active"] == true {
            details.push(
                if en {
                    "Both routes are active"
                } else {
                    "两条线路并行中"
                }
                .into(),
            );
        }
    }
    if tab == "recovery" {
        let reason = first_log_value(row, &["reason"]);
        if !reason.is_empty() {
            details.push(route_reason_label(&reason, en));
        }
    }
    if let Some(object) = row.as_object() {
        let used = [
            "ts",
            "timestamp",
            "time",
            "created_at",
            "updated_at",
            "checked_at",
            "started_at",
            "heartbeat_at",
            "source",
            "provider",
            "api_key_name",
            "model_group",
            "public_model",
            "route_key",
            "routing_state",
            "status",
            "result",
            "detail",
            "message",
            "event",
            "action",
            "error",
            "aborted",
            "late_callback",
            "heartbeat",
            "attempt_call_id",
            "attempt_outcome",
            "hedge_target",
            "queue_wait",
            "has_image_input",
            "has_image_generation_tool",
            "call_type",
            "upstream_model",
            "model",
            "client_surface",
            "upstream_surface",
            "stream",
            "upstream_stream",
            "upstream_format",
            "duration_ms",
            "time_to_first_token_ms",
            "token_generation_start_ms",
            "token_generation_end_ms",
            "usage",
            "total_tokens",
            "request_id",
            "requestId",
            "session",
            "session_id",
            "deployment_id",
            "deployment_order",
            "target_order",
            "route",
            "failed_route",
            "failed_route_key",
            "failed_deployment_id",
            "candidate_routes",
            "candidates",
            "after_constraints",
            "selected_candidates",
            "cooldown_deployments",
            "internal_attempt",
            "dispatch_mode",
            "hedge_parent",
            "parallel_attempt_active",
            "method",
            "reason",
        ];
        for (key, value) in object {
            if used.contains(&key.as_str()) {
                continue;
            }
            let display = compact_log_value(value);
            if !display.is_empty() {
                details.push(format!("{key}: {display}"));
            }
        }
    }
    details.retain(|value| !value.is_empty());
    details.join(" | ")
}

/// The long form of a cell the column had to abbreviate. The request's wire
/// pair is the only cell this table shortens (`M→C`), and its hover spells both
/// ends the way the route trace already phrases them; the status cell carries
/// the row's detail so the reason a route was chosen or refused is readable
/// without opening the record. Every other cell says its own text.
fn log_cell_tooltip(row: &Value, tab: &str, field: &str, en: bool) -> String {
    match field {
        "protocol" if tab == "requests" => {
            let client = route_protocol_label(&first_log_value(row, &["client_surface"]), en);
            let upstream = route_protocol_label(&first_log_value(row, &["upstream_surface"]), en);
            [client, upstream]
                .into_iter()
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(" → ")
        }
        "request_status" => log_cell(row, "detail", en),
        _ => String::new(),
    }
}

// Only announce short display metadata, never a detail, raw log line, key or
// account. Some legacy cells fall back to arbitrary strings or serialized JSON.
fn log_row_label(section: &str, index: usize, metadata: &[&str]) -> String {
    let mut label = format!("{section} {}", index + 1);
    for part in metadata {
        let part = part.trim();
        if part.is_empty()
            || part.len() > 96
            || !part
                .chars()
                .all(|c| c.is_alphanumeric() || " -_.:/[]()&".contains(c))
            || part.contains("://")
            || part.split([' ', '/']).any(|word| {
                let word = word.to_ascii_lowercase();
                word.starts_with("sk-")
                    || matches!(word.as_str(), "bearer" | "basic" | "authorization:")
            })
        {
            continue;
        }
        label.push_str(" · ");
        label.push_str(part);
    }
    label
}

fn log_summary(row: &Value, tab: &str, en: bool) -> (String, String, String) {
    let time = log_cell(row, "time", en);
    let (subject, status) = match tab {
        "requests" => ("client_model", "request_status"),
        "recovery" => ("client_model", "recovery_status"),
        "online-usage" => ("online_model", "online_status"),
        "actions" if row.is_object() => ("action", "status"),
        "service" => ("source", "status"),
        // On a plain-text action row the action cell is the entire message.
        _ => return (time, String::new(), String::new()),
    };
    (time, log_cell(row, subject, en), log_cell(row, status, en))
}

fn log_table_label(row: &Value, tab: &str, section: &str, index: usize, en: bool) -> String {
    let (time, subject, status) = log_summary(row, tab, en);
    log_row_label(section, index, &[&time, &subject, &status])
}

// egui reports Enter/Space on a focused click target and AccessKit activation
// as non-pointer clicks. A single pointer click only selects the row.
fn log_row_activated(response: &egui::Response) -> bool {
    response.clicked() && !response.clicked_by(egui::PointerButton::Primary)
}

fn log_cell(row: &Value, field: &str, en: bool) -> String {
    if let Some(line) = row.as_str()
        && matches!(field, "detail_service" | "action")
    {
        let stamp = log_timestamp_raw(row);
        return if stamp.is_empty() {
            line.to_owned()
        } else {
            line.split_once(&stamp)
                .unwrap()
                .1
                .trim_start_matches(']')
                .trim_start()
                .to_owned()
        };
    }
    match field {
        "time" => format_log_time(&log_timestamp_raw(row)),
        "protocol" => {
            let client = first_log_value(row, &["client_surface"]);
            let upstream = first_log_value(row, &["upstream_surface"]);
            if !client.is_empty() || !upstream.is_empty() {
                let short = |value: &str| {
                    let value = value.to_ascii_lowercase();
                    if value.contains("responses") {
                        "R"
                    } else if value.contains("chat") {
                        "C"
                    } else if value.contains("messages") || value.contains("anthropic") {
                        "M"
                    } else if value.contains("image") {
                        "I"
                    } else {
                        "?"
                    }
                };
                [short(&client), short(&upstream)]
                    .into_iter()
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>()
                    .join("→")
            } else {
                let protocol = first_log_value(row, &["protocol", "path"]);
                let value = protocol.to_ascii_lowercase();
                if value.contains("responses") {
                    "R".into()
                } else if value.contains("chat") {
                    "C".into()
                } else if value.contains("messages") || value.contains("anthropic") {
                    "M".into()
                } else if value.contains("image") {
                    "I".into()
                } else {
                    String::new()
                }
            }
        }
        "mode" => match row["stream"].as_bool() {
            Some(false) if row["upstream_stream"] == true => if en {
                "JSON→Stream"
            } else {
                "非流式→流式"
            }
            .into(),
            Some(true) if row["upstream_stream"] == false => if en {
                "Stream→JSON"
            } else {
                "流式→非流式"
            }
            .into(),
            Some(true) => if en { "Streaming" } else { "流式" }.into(),
            Some(false) => if en { "Non-streaming" } else { "非流式" }.into(),
            None => first_log_value(row, &["mode"]),
        },
        "client_model" => {
            first_log_value(row, &["public_model", "model_group", "model", "model_name"])
        }
        "upstream_model" => compact_upstream_model(&first_log_value(
            row,
            &["upstream_model", "upstream_model_name", "upstream"],
        )),
        "provider" => {
            let value = first_log_value(row, &["provider", "provider_id"]);
            if !value.is_empty() {
                value
            } else {
                match row["routing_state"].as_str().unwrap_or_default() {
                    "no_available_deployment" => if en {
                        "No route available"
                    } else {
                        "暂无可用路由"
                    }
                    .into(),
                    "model_not_configured" => if en {
                        "Model not configured"
                    } else {
                        "模型未配置"
                    }
                    .into(),
                    "gateway_auth_rejected" => if en {
                        "Local gateway rejected the key"
                    } else {
                        "本机网关拒绝密钥"
                    }
                    .into(),
                    "unselected" => if en {
                        "Pre-route failure"
                    } else {
                        "路由前失败"
                    }
                    .into(),
                    _ => String::new(),
                }
            }
        }
        "key_name" => first_log_value(row, &["api_key_name", "key_name", "key"]),
        "status" => {
            let raw = first_log_value(row, &["status", "result"]);
            if raw.is_empty() && !row["error"].is_null() {
                if en { "Failed" } else { "失败" }.into()
            } else {
                request_status_label(&raw, en)
            }
        }
        "request_status" => request_presentation(row, en).status,
        "online_status" => request_status_label(&first_log_value(row, &["status", "result"]), en),
        "recovery_status" => {
            recovery_status_label(&first_log_value(row, &["status", "result"]), en)
        }
        "action" => menu_action_label(&first_log_value(row, &["action", "method"]), en),
        "source" => {
            let value =
                first_log_value(row, &["source", "source_label", "provider", "provider_id"]);
            if value.is_empty() {
                if en { "Service" } else { "服务" }.into()
            } else {
                value
            }
        }
        "online_source" => online_source(row, en),
        "online_account" => compact_log_value(&row["source_account"]),
        "online_family" => compact_log_value(&row["source_family"]),
        "online_model" => compact_log_value(&row["model"]),
        "model" => first_log_value(row, &["model", "public_model"]),
        "account" => first_log_value(row, &["source_account", "account"]),
        "family" => first_log_value(row, &["source_family", "family"]),
        "group" => first_log_value(row, &["group"]),
        "ttft" => format_log_duration(&first_log_value(
            row,
            &["time_to_first_token_ms", "first_token_ms", "ttft_ms"],
        )),
        "duration" => format_log_duration(&first_log_value(row, &["duration_ms", "duration"])),
        "speed" => {
            let first = first_log_value(row, &["token_generation_start_ms"]);
            let end = first_log_value(row, &["token_generation_end_ms"]);
            let usage = &row["usage"];
            let mut output = first_log_value(row, &["output_tokens", "completion_tokens"]);
            if output.is_empty() {
                output = first_log_value(usage, &["output_tokens", "completion_tokens"]);
            }
            format_log_token_speed(&first, &end, &output)
        }
        "tokens" => row_tokens(row),
        "online_tokens" => online_row_tokens(row),
        "cache" => cache_cell(row),
        "online_cache" => {
            let cached = first_log_value(row, &["cache_read_tokens", "cache_tokens"]);
            let prompt = compact_log_value(&row["prompt_tokens"]);
            let written = first_log_value(row, &["cache_write_tokens"]);
            format_log_cache_hit(&cached, &prompt, &written)
        }
        "cost" => format_log_cost(&first_log_value(row, &["cost", "amount", "credit"])),
        "detail" => row_log_detail(row, "requests", en),
        "detail_service" => row_log_detail(row, "service", en),
        "detail_recovery" => row_log_detail(row, "recovery", en),
        "detail_online" => row_log_detail(row, "online-usage", en),
        other => compact_log_value(&row[other]),
    }
}

fn is_error_status(status: &str) -> bool {
    let lower = status.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("fail")
        || lower.contains("timeout")
        || lower.contains("cancel")
        || lower.contains("refus")
        || status.contains("失败")
        || status.contains("超时")
        || status.contains("中断")
        || status.contains("拒绝")
        || status.parse::<u16>().is_ok_and(|code| code >= 400)
}

fn log_columns(tab: &str, en: bool, rows: &[Value]) -> Vec<(&'static str, f32, &'static str)> {
    let label = |english: &'static str, chinese: &'static str| if en { english } else { chinese };
    match tab {
        "requests" => {
            let mut columns = vec![
                (label("LOCAL TIME", "本地时间"), 120., "time"),
                (label("Client model", "客户端模型"), 150., "client_model"),
                (label("Upstream model", "上游模型"), 150., "upstream_model"),
                (label("Provider", "供应商"), 84., "provider"),
                (label("Status", "状态"), 160., "request_status"),
                (label("Key", "密钥名"), 144., "key_name"),
                (label("Protocol", "协议"), 90., "protocol"),
                (label("Mode", "模式"), 122., "mode"),
                (label("TTFT (s)", "首字耗时(s)"), 96., "ttft"),
                (label("TOTAL (s)", "总耗时(s)"), 76., "duration"),
                (label("TOKENS/s", "速度(tok/s)"), 96., "speed"),
                (label("TOKENS (K)", "令牌数(k)"), 108., "tokens"),
            ];
            if rows.iter().any(row_cache_usage_reported) {
                columns.push((label("CACHE HIT", "缓存命中"), 68., "cache"));
            }
            columns.push((label("DETAIL", "详情"), 240., "detail"));
            columns
        }
        "service" => vec![
            (label("LOCAL TIME", "本地时间"), 120., "time"),
            (label("SOURCE", "来源"), 132., "source"),
            (label("Status", "状态"), 68., "status"),
            (label("DETAIL", "详情"), 500., "detail_service"),
        ],
        "actions" => vec![
            (label("LOCAL TIME", "本地时间"), 120., "time"),
            (label("ACTION", "动作"), 180., "action"),
            (label("Status", "状态"), 68., "status"),
        ],
        "recovery" => vec![
            (label("LOCAL TIME", "本地时间"), 120., "time"),
            (label("Client model", "客户端模型"), 142., "client_model"),
            (label("Upstream model", "上游模型"), 142., "upstream_model"),
            (label("Provider", "供应商"), 104., "provider"),
            (label("KEY", "密钥名"), 144., "key_name"),
            (label("Status", "状态"), 68., "recovery_status"),
            (label("DETAIL", "详情"), 300., "detail_recovery"),
        ],
        "online-usage" => {
            fn has_distinct(mut values: impl Iterator<Item = String>) -> bool {
                values
                    .next()
                    .is_some_and(|first| values.any(|value| value != first))
            }
            let has_source = has_distinct(rows.iter().map(|row| online_source(row, en)));
            let has_account = has_distinct(
                rows.iter()
                    .map(|row| compact_log_value(&row["source_account"])),
            );
            let has_family = rows.len() > 1
                && rows
                    .iter()
                    .any(|row| row["source_family"] != rows[0]["source_family"]);
            let has_group = rows
                .iter()
                .any(|row| !first_log_value(row, &["group"]).is_empty());
            let has_status = rows.iter().any(|row| {
                !request_status_label(&first_log_value(row, &["status"]), en).is_empty()
            });
            let has_cache = rows
                .iter()
                .any(|row| !log_cell(row, "online_cache", en).is_empty());
            let has_cost = rows
                .iter()
                .any(|row| !format_log_cost(&first_log_value(row, &["cost"])).is_empty());
            let mut columns = vec![(label("LOCAL TIME", "本地时间"), 120., "time")];
            if has_source {
                columns.push((label("SOURCE", "来源"), 118., "online_source"));
            }
            if has_account {
                columns.push((label("ACCOUNT", "账号"), 96., "online_account"));
            }
            if has_family {
                columns.push((label("TYPE", "类型"), 82., "online_family"));
            }
            columns.push((label("Public model", "公开模型"), 164., "online_model"));
            if has_group {
                columns.push((label("GROUP", "分组"), 96., "group"));
            }
            if has_status {
                columns.push((label("Status", "状态"), 64., "online_status"));
            }
            columns.push((
                label("TOKENS IN / OUT (K)", "令牌 输入 / 输出(k)"),
                140.,
                "online_tokens",
            ));
            if has_cache {
                columns.push((label("CACHE HIT", "缓存命中"), 68., "online_cache"));
            }
            if has_cost {
                columns.push((label("COST", "消耗"), 78., "cost"));
            }
            columns.push((label("TIME (s)", "耗时(s)"), 66., "duration"));
            columns
        }
        _ => vec![
            (label("LOCAL TIME", "本地时间"), 120., "time"),
            (label("SOURCE", "来源"), 132., "source"),
            (label("Status", "状态"), 68., "status"),
            (label("DETAIL", "详情"), 500., "detail"),
        ],
    }
}

/// The points a log cell spends on its two side insets. A cell cuts its text
/// where the column runs out, and the cut is what gives the pointer something
/// to say, so both the paint and the hover read the same width.
const LOG_CELL_PADDING: f32 = 16.;

fn log_cell_galley(
    ui: &egui::Ui,
    text: String,
    width: f32,
    color: egui::Color32,
) -> std::sync::Arc<egui::text::Galley> {
    let mut job =
        egui::text::LayoutJob::simple_singleline(text, egui::FontId::proportional(13.), color);
    job.wrap = egui::text::TextWrapping {
        max_width: (width - LOG_CELL_PADDING).max(0.),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.painter().layout_job(job)
}

/// The divider between two log columns is the drag handle AppKit gives a
/// resizable header. Returns the horizontal drag delta while it is dragged.
fn log_column_resize(
    ui: &mut egui::Ui,
    boundary_x: f32,
    header: egui::Rect,
    id: egui::Id,
) -> Option<f32> {
    let handle = egui::Rect::from_center_size(
        egui::pos2(boundary_x, header.center().y),
        egui::vec2(9., 24.),
    );
    let response = ui.interact(handle, id, egui::Sense::click_and_drag());
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    response.dragged().then(|| response.drag_delta().x)
}

fn recovery_reset_label(en: bool) -> &'static str {
    if en {
        "Reset Recovery / Cooldown"
    } else {
        "重置恢复和冷却"
    }
}

fn recovery_reset_width(ui: &egui::Ui, en: bool) -> f32 {
    kit::Button::secondary(recovery_reset_label(en))
        .busy(false)
        .measured_width(ui)
}

fn log_empty_surface(ui: &mut egui::Ui, text: &str, busy: bool) {
    let tokens = ui.tokens();
    let rect = kit::table_frame(ui, |ui| {
        let size = ui.available_size();
        ui.allocate_exact_size(size, egui::Sense::hover()).0
    });
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(crate::UI_FONT_SIZE),
        tokens.muted_foreground,
    );
    let spinner = 14.;
    let gap = if busy { spinner + 8. } else { 0. };
    let left = rect.center().x - (galley.size().x + gap) / 2.;
    if busy {
        ui.put(
            egui::Rect::from_center_size(
                egui::pos2(left + spinner / 2., rect.center().y),
                egui::vec2(spinner, spinner),
            ),
            crate::spinner::Spinner(spinner),
        );
    }
    ui.painter().galley(
        egui::pos2(left + gap, rect.center().y - galley.size().y / 2.),
        galley,
        tokens.muted_foreground,
    );
}

fn refreshed_request_selection(previous: &Value, next: &Value, selected: usize) -> Option<usize> {
    let old = newest_log_rows(previous).nth(selected)?;
    let id = old["request_id"].as_str().filter(|id| !id.is_empty());
    newest_log_rows(next).position(|row| match id {
        Some(id) => row["request_id"] == id,
        None => row == old,
    })
}

fn fit_log_columns(
    ui: &egui::Ui,
    mut columns: Vec<(&'static str, f32, &'static str)>,
    rows: &[Value],
    en: bool,
) -> Vec<(&'static str, f32, &'static str)> {
    if rows.is_empty() {
        return columns;
    }
    let available = (ui.available_width() - 2.).max(0.);
    let ink = ui.tokens().foreground;
    let mut detail = None;
    for (index, (label, width, field)) in columns.iter_mut().enumerate() {
        if field.starts_with("detail") {
            detail = Some(index);
            continue;
        }
        let header_font = crate::table_header_font();
        let mut widest = ui
            .painter()
            .layout_no_wrap(label.to_string(), header_font, ink)
            .size()
            .x
            * if label.is_ascii() { 1.2 } else { 1.0 };
        // Bound font shaping during history reloads, independent of the page count.
        for row in rows.iter().rev().take(32) {
            if widest + 18. >= *width {
                break;
            }
            let value = log_cell(row, field, en);
            let measured = ui
                .painter()
                .layout_no_wrap(value, egui::FontId::proportional(13.), ink)
                .size()
                .x;
            widest = widest.max(measured);
        }
        let floor = match *field {
            "time" => 120.,
            "protocol" => 56.,
            "mode" => 88.,
            "client_model" | "upstream_model" => 140.,
            _ => 0.,
        };
        *width = (*width).min((widest.ceil() + 18.).max(floor));
    }
    let total: f32 = columns.iter().map(|(_, width, _)| *width).sum();
    if total < available
        && let Some(index) = detail
    {
        columns[index].1 += available - total;
    }
    columns
}

fn txt<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or_default()
}
fn localized<'a>(item: &'a Value, en: bool, english: &str, chinese: &str) -> &'a str {
    txt(item, if en { english } else { chinese })
}
pub(crate) fn settings_field_row(
    ui: &mut egui::Ui,
    label: &str,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.;
        ui.add_space(8.);
        settings_label(ui, label);
        add_contents(ui);
    });
}

fn settings_label(ui: &mut egui::Ui, label: &str) {
    ui.allocate_ui_with_layout(
        egui::vec2(128., 26.),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_width(128.);
            ui.add(egui::Label::new(label).wrap());
        },
    );
}

#[cfg(test)]
fn with_native_settings_picker<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 20.;
        ui.spacing_mut().button_padding = egui::Vec2::new(8., 1.);
        crate::style_picker(ui);
        add(ui)
    })
    .inner
}

pub(crate) fn native_text_field(
    ui: &mut egui::Ui,
    id_salt: impl Hash,
    value: &mut String,
    width: f32,
    enabled: bool,
    hint: &str,
) -> egui::Response {
    native_text_field_inner(ui, id_salt, value, width, enabled, hint, false)
}

fn native_text_field_invalid(
    ui: &mut egui::Ui,
    id_salt: impl Hash,
    value: &mut String,
    width: f32,
    enabled: bool,
    hint: &str,
    invalid: bool,
) -> egui::Response {
    native_text_field_inner(ui, id_salt, value, width, enabled, hint, invalid)
}

fn native_text_field_inner(
    ui: &mut egui::Ui,
    id_salt: impl Hash,
    value: &mut String,
    width: f32,
    enabled: bool,
    hint: &str,
    invalid: bool,
) -> egui::Response {
    crate::kit::text_field(
        ui,
        id_salt,
        value,
        width.max(38.),
        enabled,
        hint,
        invalid,
        false,
    )
}

/// A masked single-line field for a password or other secret.
pub(crate) fn secret_text_field(
    ui: &mut egui::Ui,
    id_salt: impl Hash,
    value: &mut String,
    width: f32,
    enabled: bool,
    hint: &str,
) -> egui::Response {
    crate::kit::text_field(
        ui,
        id_salt,
        value,
        width.max(38.),
        enabled,
        hint,
        false,
        true,
    )
}

pub(crate) fn native_text_area(
    ui: &mut egui::Ui,
    id_salt: impl Hash,
    value: &mut String,
    width: f32,
    height: f32,
    enabled: bool,
    invalid: bool,
    code: bool,
    hint: &str,
) -> egui::Response {
    let tokens = ui.tokens();
    let id = ui.make_persistent_id(id_salt);
    let width = width.max(36.);
    let height = height.max(24.);
    let font = if code {
        ui.style().text_styles[&egui::TextStyle::Monospace].clone()
    } else {
        ui.style().text_styles[&egui::TextStyle::Body].clone()
    };
    let row_height = ui.fonts_mut(|fonts| fonts.row_height(&font)).max(1.0);
    let rows = ((height - 12.0).max(row_height) / row_height)
        .floor()
        .max(1.0) as usize;
    let residual = (height - (rows as f32 * row_height) - 12.0)
        .max(0.0)
        .round() as i8;
    let margin = egui::Margin {
        left: 8,
        right: 8,
        top: 6 + residual / 2,
        bottom: 6 + residual - residual / 2,
    };
    let background = ui.painter().add(egui::Shape::Noop);
    let mut field = ui.add_enabled(
        enabled,
        egui::TextEdit::multiline(value)
            .id(id)
            .frame(egui::Frame::NONE.inner_margin(margin))
            .desired_width(width - 16.)
            .min_size(egui::vec2(width, height))
            .desired_rows(rows)
            .text_color(tokens.foreground)
            .horizontal_align(egui::Align::Min)
            .font(if code {
                egui::TextStyle::Monospace
            } else {
                egui::TextStyle::Body
            })
            .hint_text(hint),
    );
    let border = if invalid {
        egui::Stroke::new(1_f32, tokens.destructive)
    } else if field.enabled() && field.has_focus() {
        egui::Stroke::new(2_f32, tokens.ring)
    } else if field.hovered() {
        egui::Stroke::new(1_f32, tokens.ring)
    } else {
        egui::Stroke::new(1_f32, tokens.input)
    };
    ui.painter().set(
        background,
        egui::epaint::RectShape::new(
            field.rect,
            4.,
            if field.enabled() {
                tokens.background
            } else {
                tokens.muted
            },
            border,
            egui::StrokeKind::Inside,
        ),
    );
    crate::form::edit_menu(ui, &mut field, value, false, true);
    field
}

pub(crate) fn switch(ui: &mut egui::Ui, value: &mut bool) -> egui::Response {
    ui.add(shadcn_egui::components::switch::Switch::new(value))
}
fn option_label<'a>(key: &str, option: &'a str, en: bool) -> &'a str {
    let (english, chinese) = match option {
        "on" => ("On", "开启"),
        "off" if key == "YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH" => {
            ("Ask the user", "提示用户重发")
        }
        "off" => ("Off", "关闭"),
        "manual" => ("Manual", "手动"),
        "auto" => ("Auto", "自动"),
        "path" => (
            "File path (no config change)",
            "文件路径（不改 Codex 配置）",
        ),
        "local" => ("Local", "本地"),
        "api" => ("API", "API"),
        "stdio" => (
            "Local MCP (edits Codex config)",
            "本地 MCP（会改 Codex 配置）",
        ),
        "http" => ("HTTP endpoint", "HTTP 端点"),
        "error" => ("Error", "直接报错"),
        "recovery" => ("Recover", "恢复"),
        "recovery_cooldown" => ("Recover + cooldown", "恢复并冷却"),
        "turn" => ("Also this turn", "也处理本轮"),
        "history" => ("History only", "只处理历史"),
        "inherit" => ("Inherit (advanced JSON)", "跟随（高级 JSON）"),
        _ => return option,
    };
    if en { english } else { chinese }
}

const DSH_VISION_ROUTER_QUICK_KEYS: [&str; 7] = [
    "YOUNG_ROUTER_DSH_VISION_ROUTER_ENABLED",
    "YOUNG_ROUTER_DSH_VISION_ROUTER_BACKEND",
    "YOUNG_ROUTER_DSH_VISION_ROUTER_FREE_FALLBACK",
    "YOUNG_ROUTER_DSH_VISION_ROUTER_TIMEOUT_SECONDS",
    "YOUNG_ROUTER_DSH_VISION_ROUTER_MAX_TOKENS",
    "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_OLLAMA_ENABLED",
    "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_LM_STUDIO_ENABLED",
];
const DSH_VISION_ROUTER_CONFIG_KEY: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON";

fn runtime_default<'a>(item: &'a Value) -> &'a str {
    match txt(item, "key") {
        "YOUNG_ROUTER_DSH_VISION_ROUTER_ENABLED"
        | "YOUNG_ROUTER_DSH_VISION_ROUTER_FREE_FALLBACK" => "on",
        "YOUNG_ROUTER_DSH_VISION_ROUTER_BACKEND" => "auto",
        "YOUNG_ROUTER_DSH_VISION_ROUTER_TIMEOUT_SECONDS" => "45",
        "YOUNG_ROUTER_DSH_VISION_ROUTER_MAX_TOKENS" => "4096",
        "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_OLLAMA_ENABLED"
        | "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_LM_STUDIO_ENABLED" => "off",
        _ => txt(item, "default"),
    }
}

fn runtime_quick_option(key: &str) -> bool {
    DSH_VISION_ROUTER_QUICK_KEYS.contains(&key)
}
fn boolean_truth(value: &str) -> bool {
    matches!(value, "1" | "true" | "yes" | "on" | "auto" | "enabled")
}

fn runtime_default_display(item: &Value, en: bool) -> String {
    let key = txt(item, "key");
    let kind = txt(item, "kind");
    let default = runtime_default(item);
    if matches!(kind, "boolean" | "toggle" | "bool" | "bool_auto") {
        if boolean_truth(default) {
            if en { "Enabled" } else { "已启用" }.into()
        } else if en {
            "Disabled".into()
        } else {
            "已停用".into()
        }
    } else if matches!(kind, "select" | "choice" | "enum") {
        option_label(key, default, en).into()
    } else if default.is_empty() {
        if en { "(Empty)" } else { "(空)" }.into()
    } else {
        default.into()
    }
}

/// The left column of a runtime setting row: the shadcn `Label`, the help
/// sentence and the default value as muted text.
/// A section title on a settings page, above its rows.
fn settings_section_title(ui: &mut egui::Ui, title: &str) {
    ui.add(egui::Label::new(RichText::new(title).size(15.).semibold()));
}

/// The rule between two sections of a settings page.
fn settings_section_divider(ui: &mut egui::Ui) {
    ui.add_space(20.);
    crate::kit::divider(ui);
    ui.add_space(16.);
}

/// The rule between two settings rows.
fn settings_row_divider(ui: &mut egui::Ui) {
    ui.add_space(12.);
    crate::kit::divider(ui);
    ui.add_space(12.);
}

/// The heading of a settings row: its title, its description, an optional
/// further note and, where the setting has one, its default value. The same
/// heading serves the runtime settings and the pages whose rows are not
/// described by the runtime schema.
fn settings_row_heading(
    ui: &mut egui::Ui,
    title: &str,
    help: &str,
    note: Option<&str>,
    default: Option<String>,
    en: bool,
) {
    use shadcn_egui::components::label::{Label, description};
    ui.add(Label::new(title));
    if !help.is_empty() {
        description(ui, help);
    }
    if let Some(note) = note.filter(|note| !note.is_empty()) {
        description(ui, note);
    }
    if let Some(default) = default {
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "{}: {default}",
                    if en { "Default" } else { "默认值" }
                ))
                .size(12.)
                .color(ui.tokens().muted_foreground),
            )
            .wrap(),
        );
    }
}

fn runtime_label(item: &Value, en: bool) -> &str {
    [
        localized(item, en, "label", "label_zh"),
        txt(item, "label"),
        txt(item, "key"),
    ]
    .into_iter()
    .find(|label| !label.is_empty())
    .unwrap_or_default()
}

// Keep the widget's own role, selection, value and password masking intact.
fn name_runtime_control(response: &egui::Response, item: &Value, en: bool, action: Option<&str>) {
    response.ctx.accesskit_node_builder(response.id, |node| {
        let label = runtime_label(item, en);
        if let Some(action) = action {
            node.set_label(format!("{action} {label}"));
        } else {
            node.set_label(label);
        }
    });
}

fn runtime_row_heading(ui: &mut egui::Ui, item: &Value, en: bool, hint: Option<&str>) {
    settings_row_heading(
        ui,
        runtime_label(item, en),
        localized(item, en, "help", "help_zh"),
        hint,
        Some(runtime_default_display(item, en)),
        en,
    );
}

/// One runtime setting as a shadcn settings row: the heading on the left,
/// the controls flush with the trailing edge and centred in the row's
/// height, the two stacked where the pane is narrow. A modified setting is
/// marked by a primary bar beside the row.
///
/// The wide layout is laid out in a single pass. The controls are laid out
/// once, unseen and inert, to learn how wide they are; the heading then
/// wraps in the width they leave it, and the controls are laid out again,
/// for real, in a box that ends at the trailing edge. A row laid out that
/// way needs no second look, so it never asks egui to redo the pass.
fn runtime_row(
    ui: &mut egui::Ui,
    modified: bool,
    add_heading: impl FnOnce(&mut egui::Ui),
    mut add_controls: impl FnMut(&mut egui::Ui),
) {
    let response = ui.scope(|ui| {
        if ui.available_width() < 560. {
            ui.spacing_mut().item_spacing.y = 4.;
            ui.vertical(|ui| {
                add_heading(ui);
                ui.add_space(4.);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.;
                    add_controls(ui);
                });
            });
            return;
        }
        let room = ui.available_rect_before_wrap();
        let gap = 16.;
        // Unseen and inert, the controls take their own widths. The room
        // runs to the trailing edge so nothing of theirs is capped.
        let mut measure = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("runtime-row-measure")
                .max_rect(room)
                .layout(egui::Layout::left_to_right(egui::Align::Min))
                .invisible(),
        );
        measure.spacing_mut().item_spacing.x = 8.;
        add_controls(&mut measure);
        let controls_width = measure.min_rect().width();
        // The heading wraps in the width the controls leave it.
        let left_width = (room.width() - controls_width - gap).max(120.);
        let mut heading = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("runtime-row-heading")
                .max_rect(egui::Rect::from_min_size(
                    room.min,
                    egui::vec2(left_width, 0.),
                ))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        heading.set_min_width(left_width);
        add_heading(&mut heading);
        let height = heading.min_rect().height();
        // For real: in a box that ends at the trailing edge and is as high
        // as the heading, which centres the controls in it.
        let mut controls = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("runtime-row-controls")
                .max_rect(egui::Rect::from_min_max(
                    egui::pos2(room.right() - controls_width, room.top()),
                    egui::pos2(room.right(), room.top() + height),
                ))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        controls.spacing_mut().item_spacing.x = 8.;
        add_controls(&mut controls);
        let height = height.max(controls.min_rect().height());
        ui.advance_cursor_after_rect(egui::Rect::from_min_size(
            room.min,
            egui::vec2(room.width(), height),
        ));
    });
    paint_runtime_marker(ui, response.response.rect, modified);
}

fn runtime_row_error(ui: &mut egui::Ui, error: &str) {
    ui.add_space(6.);
    ui.add(
        egui::Label::new(
            RichText::new(error)
                .size(12.)
                .color(ui.tokens().destructive),
        )
        .wrap(),
    );
}

fn paint_runtime_marker(ui: &egui::Ui, rect: egui::Rect, active: bool) {
    if active {
        let accent = ui.tokens().primary;
        ui.painter().rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.left() - 12., rect.top() + 3.),
                egui::vec2(2., (rect.height() - 6.).max(16.)),
            ),
            1.,
            accent,
        );
    }
}

fn runtime_reset_button(ui: &mut egui::Ui, en: bool) -> egui::Response {
    kit::tool_button(
        ui,
        &shadcn_egui::icons::lucide::ROTATE_CCW,
        if en {
            "Reset to default"
        } else {
            "恢复默认值"
        },
        ui.is_enabled(),
    )
}

/// The trailing 24 pt slot of every row: holds the reset tool when the
/// setting differs from its default, so the controls line up across rows.
fn runtime_reset_slot(ui: &mut egui::Ui, item: &Value, modified: bool, en: bool) -> bool {
    ui.allocate_ui_with_layout(
        egui::Vec2::splat(kit::TOOL_SIZE),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(egui::Vec2::splat(kit::TOOL_SIZE));
            if !modified {
                return false;
            }
            let response = runtime_reset_button(ui, en);
            name_runtime_control(
                &response,
                item,
                en,
                Some(if en {
                    "Reset to default:"
                } else {
                    "恢复默认值："
                }),
            );
            response.clicked()
        },
    )
    .inner
}

fn runtime_clear_label(item: &Value, en: bool) -> &'static str {
    if item["will_clear"] == true {
        if en { "Will Clear" } else { "将清除" }
    } else if en {
        "Clear"
    } else {
        "清除"
    }
}

fn runtime_clear_button(ui: &mut egui::Ui, item: &Value, en: bool, busy: bool) -> bool {
    let action = runtime_clear_label(item, en);
    let response = kit::Button::destructive(action)
        .enabled(item["retained"] == true && item["will_clear"] != true && !busy)
        .show(ui);
    name_runtime_control(&response, item, en, Some(action));
    response.clicked()
}

fn runtime_secret_control(
    ui: &mut egui::Ui,
    item: &Value,
    field: &mut SecretField,
    en: bool,
) -> (bool, bool) {
    let key = txt(item, "key");
    let default = runtime_default(item);
    let snapshot_value = txt(item, "value");
    let modified = !snapshot_value.is_empty() && snapshot_value != default;
    let retained_hint = (item["retained"] == true).then_some(if en {
        "Existing secret is retained until replaced or cleared."
    } else {
        "现有密钥会保留，直到被替换或清除。"
    });
    let mut clear = false;
    let mut commit = false;
    let enabled = !field.busy();
    runtime_row(
        ui,
        modified,
        |ui| runtime_row_heading(ui, item, en, retained_hint),
        |ui| {
            let response = secret_text_field(
                ui,
                ("runtime-secret", key),
                &mut field.value,
                220.,
                enabled,
                "",
            );
            name_runtime_control(&response, item, en, None);
            commit |= field.changed()
                && (response.lost_focus()
                    || response.has_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter)));
            clear |= runtime_clear_button(ui, item, en, field.busy());
        },
    );
    if let Some(error) = &field.error {
        runtime_row_error(ui, error);
    }
    (clear, commit)
}

fn runtime_json_control(
    ui: &mut egui::Ui,
    item: &Value,
    field: &mut SecretField,
    en: bool,
) -> (bool, bool) {
    let key = txt(item, "key");
    let default = runtime_default(item);
    let snapshot_value = txt(item, "value");
    let modified = !snapshot_value.is_empty() && snapshot_value != default;
    let hint = if !field.loaded() {
        if en {
            "Reading the current configuration…"
        } else {
            "正在读取当前配置…"
        }
    } else if item["retained"] == true {
        if en {
            "Existing secret is retained until replaced or cleared."
        } else {
            "现有密钥会保留，直到被替换或清除。"
        }
    } else if en {
        "Paste or type JSON here. It is validated when the settings are saved."
    } else {
        "在这里粘贴或输入 JSON；保存时会校验配置。"
    };
    let mut clear = false;
    let mut commit = false;
    runtime_row(
        ui,
        modified,
        |ui| runtime_row_heading(ui, item, en, None),
        |ui| {
            clear |= runtime_clear_button(ui, item, en, field.busy());
        },
    );
    ui.add_space(10.);
    let enabled = field.loaded() && !field.busy();
    let invalid = field.error.is_some();
    let mut response = ui.add_enabled(
        enabled,
        shadcn_egui::components::textarea::Textarea::new(&mut field.value)
            .id_salt(("runtime-json", key))
            .hint_text(hint)
            .desired_width(f32::INFINITY)
            .invalid(invalid),
    );
    name_runtime_control(&response, item, en, None);
    crate::form::edit_menu(ui, &mut response, &mut field.value, false, true);
    if response.lost_focus() && field.loaded() && !field.busy() {
        let next = field.value.trim();
        if next != field.baseline.trim() {
            if !next.is_empty() && serde_json::from_str::<Value>(next).is_err() {
                field.error = Some(
                    if en {
                        "This is not valid JSON, so the change was not saved."
                    } else {
                        "这不是有效的 JSON，改动未保存。"
                    }
                    .into(),
                );
            } else {
                commit = true;
            }
        }
    }
    if let Some(error) = &field.error {
        runtime_row_error(ui, error);
    }
    ui.add_space(8.);
    ui.add(
        egui::Label::new(
            RichText::new(if en {
                "Clear the field to restore the built-in template."
            } else {
                "清除输入框即可恢复内置模板。"
            })
            .size(12.)
            .color(ui.tokens().muted_foreground),
        )
        .wrap(),
    );
    (clear, commit)
}

fn runtime_number_error(item: &Value, value: &str, en: bool) -> Option<String> {
    let text = value.trim();
    let storage = txt(item, "storage_kind");
    if text.is_empty() && storage.starts_with("optional") {
        return None;
    }
    let integer = matches!(storage, "integer" | "int" | "optional_int")
        || matches!(txt(item, "kind"), "integer" | "int");
    if integer && !text.is_empty() && text.parse::<i64>().is_err() {
        return Some(
            if en {
                "Enter a whole number"
            } else {
                "请输入整数"
            }
            .into(),
        );
    }
    let Some(number) = text.parse::<f64>().ok().filter(|n| n.is_finite()) else {
        return Some(
            if en {
                "Enter a number"
            } else {
                "请输入数字"
            }
            .into(),
        );
    };
    let min = item["minimum"].as_f64();
    let max = item["maximum"].as_f64();
    if min.is_some_and(|min| number < min) || max.is_some_and(|max| number > max) {
        return Some(match (min, max) {
            (Some(min), Some(max)) if en => format!("Enter a value between {min} and {max}"),
            (Some(min), Some(max)) => format!("请输入 {min} - {max} 之间的值"),
            (Some(min), _) if en => format!("Enter a value of at least {min}."),
            (Some(min), _) => format!("请输入不小于 {min} 的值。"),
            (_, Some(max)) if en => format!("Enter a value no greater than {max}."),
            (_, Some(max)) => format!("请输入不大于 {max} 的值。"),
            _ => unreachable!(),
        });
    }
    None
}

fn runtime_control(
    ui: &mut egui::Ui,
    item: &Value,
    value: &mut String,
    en: bool,
) -> Option<String> {
    let key = txt(item, "key");
    let default = runtime_default(item);
    let unit = localized(item, en, "unit", "unit_zh");
    let kind = txt(item, "kind");
    let storage_kind = txt(item, "storage_kind");
    let boolean = matches!(kind, "boolean" | "toggle" | "bool" | "bool_auto");
    let select = matches!(kind, "select" | "choice" | "enum");
    let numeric = matches!(
        storage_kind,
        "number"
            | "integer"
            | "int"
            | "float"
            | "mb"
            | "optional_int"
            | "optional_float"
            | "optional_mb"
    ) || matches!(kind, "number" | "integer" | "int" | "float");
    let optional = storage_kind.starts_with("optional");
    let mut validation = if numeric && !boolean && !select {
        runtime_number_error(item, value, en)
    } else {
        None
    };
    let modified = (validation.is_some() || !value.is_empty())
        && if boolean {
            let current = if boolean_truth(value.as_str()) {
                "1"
            } else {
                "0"
            };
            let fallback = if boolean_truth(default) { "1" } else { "0" };
            current != fallback
        } else {
            value != default
        };
    let mut commit: Option<String> = None;
    let mut reset = false;
    runtime_row(
        ui,
        modified,
        |ui| runtime_row_heading(ui, item, en, None),
        |ui| {
            if boolean {
                let mut enabled = boolean_truth(value.as_str());
                let response = switch(ui, &mut enabled);
                name_runtime_control(&response, item, en, None);
                if response.changed() {
                    let next = match (kind, enabled) {
                        ("bool_auto", true) => "auto",
                        ("bool_auto", false) => "off",
                        (_, true) => "1",
                        (_, false) => "0",
                    };
                    *value = next.to_owned();
                    commit = Some(next.to_owned());
                }
            } else if select {
                let options: Vec<&str> = item["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|option| !(runtime_quick_option(key) && *option == "inherit"))
                    .collect();
                let labels: Vec<&str> = options
                    .iter()
                    .map(|option| option_label(key, option, en))
                    .collect();
                let mut selected = options
                    .iter()
                    .position(|option| *option == value.as_str())
                    .unwrap_or(options.len());
                let response = ui.add(
                    shadcn_egui::components::select::Select::new(
                        "runtime-choice",
                        &mut selected,
                        &labels,
                    )
                    .placeholder(option_label(key, value, en)),
                );
                name_runtime_control(&response, item, en, None);
                if response.changed()
                    && let Some(option) = options.get(selected)
                {
                    commit = Some((*option).to_owned());
                }
            } else {
                let hint = if optional {
                    if en { "Use default" } else { "使用默认值" }
                } else {
                    ""
                };
                let response = native_text_field_invalid(
                    ui,
                    ("runtime-value", key),
                    value,
                    if numeric { 96. } else { 220. },
                    true,
                    hint,
                    validation.is_some(),
                );
                name_runtime_control(&response, item, en, None);
                if numeric && response.changed() {
                    validation = runtime_number_error(item, value, en);
                }
                if !unit.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(unit).size(13.).color(ui.tokens().foreground),
                        )
                        .truncate(),
                    );
                }
                if validation.is_none()
                    && (response.lost_focus()
                        || response.has_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                {
                    let current = if numeric {
                        value.trim()
                    } else {
                        value.as_str()
                    };
                    if numeric && optional && current.is_empty() {
                        commit = Some(String::new());
                    } else if current != txt(item, "value") {
                        commit = Some(value.clone());
                    }
                }
            }
            if runtime_reset_slot(ui, item, modified, en) {
                reset = true;
            }
        },
    );
    if reset {
        *value = default.to_owned();
        validation = None;
        commit = Some(default.to_owned());
    }
    if let Some(error) = &validation {
        runtime_row_error(ui, error);
    }
    commit
}

#[cfg(test)]
#[test]
fn log_column_divider_reports_horizontal_drag_delta() {
    use egui::{Event, PointerButton, RawInput};

    let context = egui::Context::default();
    let start = std::cell::Cell::new(None);
    let delta = std::cell::Cell::new(None);
    let frame = |events| {
        let _ = context.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320., 120.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let header =
                        egui::Rect::from_min_size(egui::pos2(10., 10.), egui::vec2(300., 24.));
                    let boundary = 110.;
                    start.set(Some(egui::pos2(boundary, header.center().y)));
                    delta.set(log_column_resize(
                        ui,
                        boundary,
                        header,
                        egui::Id::new("test-log-column-resize"),
                    ));
                });
            },
        );
    };
    frame(vec![]);
    let press = start.get().expect("header renders");
    frame(vec![
        Event::PointerMoved(press),
        Event::PointerButton {
            pos: press,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    let mut moved = 0.;
    let mut seen = None;
    for _ in 0..8 {
        moved += 8.;
        frame(vec![Event::PointerMoved(egui::pos2(
            press.x + moved,
            press.y,
        ))]);
        if let Some(value) = delta.get() {
            seen = Some(value);
        }
    }
    assert!(seen.is_some_and(|value| value > 0.), "drag delta {seen:?}");
    frame(vec![Event::PointerButton {
        pos: egui::pos2(press.x + moved, press.y),
        button: PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }]);
}

#[test]
fn return_only_confirms_a_non_destructive_default() {
    use egui::{Event, Key, Modifiers, RawInput};

    for (kind, expected) in [
        (kit::DecisionKind::Primary, DecisionResult::Confirm),
        (kit::DecisionKind::Destructive, DecisionResult::Open),
    ] {
        let context = egui::Context::default();
        let answer = std::cell::Cell::new(DecisionResult::Open);
        let _ = context.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(420., 160.),
                )),
                events: vec![Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    answer.set(decision_buttons(ui, "Keep Editing", "Confirm", kind));
                });
            },
        );
        assert_eq!(answer.get(), expected, "{kind:?}");
    }

    // When a cancel button owns focus, Return activates cancel instead of
    // falling through to the dialog's non-destructive default.
    let context = egui::Context::default();
    let cancel_id = std::cell::Cell::new(None);
    let screen = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(420., 160.),
    ));
    let _ = context.run(
        RawInput {
            screen_rect: screen,
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let width = ((ui.available_width() - 8.) * 0.5).max(68.);
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.;
                        let cancel = kit::Button::secondary("Keep Editing").answer(ui, width);
                        cancel_id.set(Some(cancel.id));
                        let _ = kit::Button::primary("Confirm").answer(ui, width);
                    });
                });
                ui.memory_mut(|memory| memory.request_focus(cancel_id.get().unwrap()));
            });
        },
    );
    let answer = std::cell::Cell::new(DecisionResult::Open);
    let _ = context.run(
        RawInput {
            screen_rect: screen,
            events: vec![Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                answer.set(decision_buttons(
                    ui,
                    "Keep Editing",
                    "Confirm",
                    kit::DecisionKind::Primary,
                ));
            });
        },
    );
    assert_eq!(answer.get(), DecisionResult::Cancel);

    // A disabled panel must not turn the same Enter key into a confirmation.
    let disabled_context = egui::Context::default();
    let answer = std::cell::Cell::new(DecisionResult::Open);
    let _ = disabled_context.run(
        RawInput {
            screen_rect: screen,
            events: vec![Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.add_enabled_ui(false, |ui| {
                    answer.set(decision_buttons(
                        ui,
                        "Keep Editing",
                        "Confirm",
                        kit::DecisionKind::Primary,
                    ));
                });
            });
        },
    );
    assert_eq!(answer.get(), DecisionResult::Open);
}

#[cfg(test)]
mod settings_interactions {
    use super::*;
    use egui::{
        Event, Key, Modifiers,
        accesskit::{Action, ActionRequest, NodeId, Role, TreeId, TreeUpdate},
    };

    fn context() -> egui::Context {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        ctx.enable_accesskit();
        ctx
    }

    fn frame(
        ctx: &egui::Context,
        events: Vec<Event>,
        draw: impl FnMut(&mut egui::Ui),
    ) -> TreeUpdate {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(990., 660.),
                )),
                events,
                ..Default::default()
            },
            draw,
        )
        .platform_output
        .accesskit_update
        .unwrap()
    }

    fn id(tree: &TreeUpdate, role: Role, label: &str) -> NodeId {
        tree.nodes
            .iter()
            .find(|(_, node)| {
                node.role() == role && !node.is_disabled() && node.label() == Some(label)
            })
            .unwrap_or_else(|| panic!("missing {role:?} named {label}"))
            .0
    }

    fn action(target_node: NodeId, action: Action) -> Event {
        Event::AccessKitActionRequest(ActionRequest {
            target_node,
            action,
            target_tree: TreeId::ROOT,
            data: None,
        })
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn runtime_number_error_survives_blur_until_correction_or_reset() {
        let ctx = context();
        let item = json!({"key":"limit", "label":"Limit", "kind":"integer", "storage_kind":"int", "value":"3", "default":"3", "minimum":1, "maximum":10});
        let draw = |value: &mut String, events| {
            let mut commit = None;
            let tree = frame(&ctx, events, |ui| {
                commit = runtime_control(ui, &item, value, true)
            });
            (tree, commit)
        };
        let error = |tree: &TreeUpdate| {
            tree.nodes.iter().any(|(_, n)| {
                n.role() == Role::Label && n.value() == Some("Enter a value between 1 and 10")
            })
        };
        let mut draft = String::from("3");
        let input = id(&draw(&mut draft, vec![]).0, Role::TextInput, "Limit");
        assert_eq!(
            draw(&mut draft, vec![action(input, Action::Focus)]).0.focus,
            input
        );
        assert!(draw(&mut draft, vec![Event::Text("9".into())]).1.is_none());
        let (blur, commit) = draw(&mut draft, vec![key(Key::Tab)]);
        assert_ne!(blur.focus, input);
        assert!(commit.is_none() && error(&blur));
        for _ in 0..3 {
            let (tree, commit) = draw(&mut draft, vec![]);
            assert!(error(&tree) && commit.is_none());
        }
        draw(&mut draft, vec![action(input, Action::Focus)]);
        let mut select = key(Key::A);
        if let Event::Key { modifiers, .. } = &mut select {
            *modifiers = Modifiers::COMMAND;
        }
        let (fixed, commit) = draw(&mut draft, vec![select, Event::Text("5".into())]);
        assert!(!error(&fixed) && commit.is_none());
        assert_eq!(
            draw(&mut draft, vec![key(Key::Enter)]).1.as_deref(),
            Some("5")
        );
        draft.clear();
        let tree = draw(&mut draft, vec![]).0;
        assert!(
            tree.nodes
                .iter()
                .any(|(_, n)| n.value() == Some("Enter a number"))
        );
        let reset = id(&tree, Role::Button, "Reset to default: Limit");
        let (tree, commit) = draw(&mut draft, vec![action(reset, Action::Click)]);
        assert_eq!(commit.as_deref(), Some("3"));
        assert_eq!(draft, "3");
        assert!(
            !tree
                .nodes
                .iter()
                .any(|(_, n)| n.value() == Some("Enter a number"))
        );
    }

    #[test]
    fn runtime_numeric_rules_respect_optional_whole_numbers_and_finite_bounds() {
        let int = json!({"storage_kind":"optional_int", "minimum":1, "maximum":5});
        for valid in ["", "  ", "1", " 5 "] {
            assert!(runtime_number_error(&int, valid, true).is_none());
        }
        assert_eq!(
            runtime_number_error(&int, "1.5", false).as_deref(),
            Some("请输入整数")
        );
        let float = json!({"storage_kind":"float", "minimum":0.25});
        for invalid in ["", "NaN", "inf", "-inf", "1e999", "0.1"] {
            assert!(runtime_number_error(&float, invalid, true).is_some());
        }
        assert!(runtime_number_error(&float, "0.25", true).is_none());
        assert!(runtime_number_error(&json!({"maximum":3}), "3.5", true).is_some());
    }

    #[test]
    fn runtime_controls_have_localized_names_and_keep_password_masking() {
        for en in [true, false] {
            let ctx = context();
            let tree = frame(&ctx, vec![], |ui| {
                for (kind, name, zh, value) in [
                    ("toggle", "Parallel", "并行", "1"),
                    ("choice", "Mode", "模式", "auto"),
                    ("text", "Path", "路径", "local"),
                    ("secret", "Token", "密钥", "private-placeholder"),
                    ("json", "Config", "配置", "{}"),
                ] {
                    let item = json!({"key":kind, "kind":kind, "label":name, "label_zh":zh, "options":["auto","manual"], "retained":true});
                    ui.push_id(kind, |ui| {
                        let mut field = SecretField::default();
                        field.adopt(value.into());
                        match kind {
                            "secret" => {
                                runtime_secret_control(ui, &item, &mut field, en);
                            }
                            "json" => {
                                runtime_json_control(ui, &item, &mut field, en);
                            }
                            _ => {
                                runtime_control(ui, &item, &mut field.value, en);
                            }
                        }
                    });
                }
            });
            for (role, name, zh) in [
                (Role::CheckBox, "Parallel", "并行"),
                (Role::ComboBox, "Mode", "模式"),
                (Role::TextInput, "Path", "路径"),
                (Role::PasswordInput, "Token", "密钥"),
                (Role::MultilineTextInput, "Config", "配置"),
                (Role::Button, "Clear Token", "清除 密钥"),
                (Role::Button, "Clear Config", "清除 配置"),
                (Role::Button, "Reset to default: Path", "恢复默认值： 路径"),
            ] {
                id(&tree, role, if en { name } else { zh });
            }
            assert!(tree.nodes.iter().all(|(_, n)| {
                [n.label(), n.value()]
                    .into_iter()
                    .flatten()
                    .all(|s| !s.contains("private-placeholder"))
            }));
        }
    }

    #[test]
    fn log_labels_exclude_bodies_credentials_and_unstructured_lines() {
        let row = json!({"time":"12-30 09:15:40", "model":"sample", "action":"open-logs", "status":"success", "source":"worker", "api_key_name":"private", "key":"private", "message":"private", "detail":"private", "source_account":"private"});
        for tab in ["requests", "service", "actions", "recovery", "online-usage"] {
            let name = log_table_label(&row, tab, "日志", 2, false);
            assert!(
                name.contains("09:15:40") && name.contains("成功") && !name.contains("private")
            );
        }
        assert_eq!(
            log_table_label(&json!("raw private line"), "actions", "Menu", 0, true),
            "Menu 1"
        );
        let malformed = json!({"model":{"detail":"private"}, "status":"Bearer private", "time":"https://private"});
        assert_eq!(
            log_table_label(&malformed, "requests", "Requests", 0, true),
            "Requests 1"
        );
    }

    #[test]
    fn mobile_log_tap_opens_the_visible_record_without_horizontal_scroll() {
        let ctx = context();
        crate::mobile::set_web(&ctx, true);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"language":"en"}).into();
        let mut settings = Settings {
            logs_id: Some(42),
            log: Some(
                json!({"tab":"requests", "records":[
                    {"model":"older"}, {"model":"latest", "status":"success"}
                ]})
                .into(),
            ),
            ..Settings::default()
        };
        let mut draw = |events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(320., 560.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| settings.log_body(ui, &mut api),
            )
            .platform_output
            .accesskit_update
            .unwrap()
        };
        let tree = draw(vec![]);
        let target = id(&tree, Role::Button, "Requests 1 · latest · Success");
        let row = tree
            .nodes
            .iter()
            .find(|(node_id, _)| *node_id == target)
            .unwrap()
            .1
            .bounds()
            .unwrap();
        assert!(
            row.x0 >= 0. && row.x1 <= 320. && row.y1 - row.y0 >= f64::from(crate::mobile::TARGET)
        );
        let pos = egui::pos2(
            ((row.x0 + row.x1) * 0.5) as f32,
            ((row.y0 + row.y1) * 0.5) as f32,
        );
        let pointer = |pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        draw(vec![Event::PointerMoved(pos), pointer(true)]);
        draw(vec![pointer(false)]);
        assert!(settings.log_detail_open);
        assert_eq!(settings.log_detail.as_ref().unwrap()["model"], "latest");
    }

    #[test]
    fn focused_log_rows_open_the_matching_record_or_inspector() {
        for activation in [Key::Enter, Key::Space] {
            let ctx = context();
            let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
            api.snapshot = json!({"language":"en"}).into();
            for (tab, section, mode) in [
                ("requests", "Requests", 0),
                ("online-usage", "Online Usage", 1),
            ] {
                let mut settings = Settings::default();
                settings.open_logs_tab(tab);
                settings.logs_id = Some(42);
                settings.log = Some(json!({"tab":tab, "records":[{"model":"target", "status":"success", "detail":"private"},{"model":"newer"}]}).into());
                let mut draw = |events| frame(&ctx, events, |ui| settings.logs(ui, &mut api));
                let row = id(
                    &draw(vec![]),
                    Role::Button,
                    &format!("{section} 2 · target · Success"),
                );
                assert_eq!(draw(vec![action(row, Action::Focus)]).focus, row);
                draw(vec![key(activation)]);
                assert_eq!(settings.log_selected, Some(1));
                assert!(settings.log_detail_open && settings.log_detail_mode == mode);
                assert_eq!(settings.log_detail.unwrap()["model"], "target");
                if tab == "requests" {
                    let text = settings.log_detail_text.as_ref().unwrap().1.as_ref();
                    assert!(text.starts_with("DETAIL: private\n\n"), "{text}");
                }
            }
            let mut settings = Settings::default();
            let trace = |model: &str| RouteTraceRequest {
                time: "09:10:11".into(),
                model: model.into(),
                attempts: vec![],
                rows: vec![json!({"model":model})],
                route_summary: "private".into(),
                outcome: "failed".into(),
            };
            let traces = [trace("first"), trace("second")];
            let mut draw = |events| {
                frame(&ctx, events, |ui| {
                    settings.route_trace_log(ui, &traces, true)
                })
            };
            let row = id(
                &draw(vec![]),
                Role::Button,
                "Route trace 2 · 09:10:11 · second · Route failed",
            );
            draw(vec![action(row, Action::Focus)]);
            draw(vec![key(activation)]);
            assert_eq!(settings.log_detail.unwrap()[0]["model"], "second");
            let mut settings = Settings::default();
            let log = json!({"records":[{"id":"relay-login"},{"id":"webdav-sync","history":[{"started_at":"09:20:00","outcome":"failed"}]}]});
            let mut draw = |events| {
                frame(&ctx, events, |ui| {
                    settings.scheduled_tasks_log(ui, &log, true)
                })
            };
            let task = id(
                &draw(vec![]),
                Role::Button,
                "Task 2 · WebDAV Sync · 09:20:00 · N/A",
            );
            draw(vec![action(task, Action::Focus)]);
            let inspector = draw(vec![key(activation)]);
            let run = id(&inspector, Role::Button, "Run 1 · 09:20:00 · Failed");
            draw(vec![action(run, Action::Focus)]);
            draw(vec![key(activation)]);
            assert_eq!(settings.log_selected, Some(1));
            assert_eq!(settings.log_run_selected, Some(0));
            let detail = settings.log_detail.unwrap();
            assert_eq!(detail["task"]["id"], "webdav-sync");
            assert!(detail["execution"]["detail"]["note"].is_string());
        }
    }
}

#[test]
fn runtime_secret_control_masks_values_and_uses_destructive_clear() {
    use egui::{RawInput, epaint::Shape};

    let context = egui::Context::default();
    crate::install_style(&context);
    let item = json!({
        "key":"runtime-secret-test",
        "label":"Private token",
        "kind":"secret",
        "value":"configured",
        "default":"",
        "retained":true
    });
    let mut field = SecretField::default();
    field.adopt("private-value-never-rendered".into());
    let output = context.run_ui(
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720., 180.),
            )),
            ..Default::default()
        },
        |ui| {
            let _ = runtime_secret_control(ui, &item, &mut field, true);
        },
    );
    let text = output
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            Shape::Text(shape) => Some(shape.galley.text().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !text
            .iter()
            .any(|value| value.contains("private-value-never-rendered"))
    );
    assert!(text.iter().any(|value| value == "Clear"));
    assert!(
        text.iter()
            .any(|value| value == "Existing secret is retained until replaced or cleared.")
    );
}

#[test]
fn runtime_reset_button_keeps_its_hit_area_and_click_action() {
    use egui::{Event, PointerButton, RawInput};

    let context = egui::Context::default();
    let rect = std::cell::Cell::new(None);
    let clicked = std::cell::Cell::new(false);
    let enabled = std::cell::Cell::new(true);
    let frame = |events| {
        let _ = context.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320., 80.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.add_enabled_ui(enabled.get(), |ui| {
                        let response = runtime_reset_button(ui, true);
                        assert_eq!(response.enabled(), enabled.get());
                        rect.set(Some(response.rect));
                        clicked.set(response.clicked());
                    });
                });
            },
        );
    };
    frame(vec![]);
    let button = rect.get().expect("reset button renders");
    assert_eq!(button.size(), egui::vec2(24., 24.));
    let point = button.center();
    frame(vec![
        Event::PointerMoved(point),
        Event::PointerButton {
            pos: point,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        Event::PointerButton {
            pos: point,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    assert!(clicked.get());
    enabled.set(false);
    frame(vec![]);
    frame(vec![
        Event::PointerMoved(point),
        Event::PointerButton {
            pos: point,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        Event::PointerButton {
            pos: point,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    assert!(
        !clicked.get(),
        "the reset tool inherits its section's disabled state"
    );
    assert_eq!(rect.get().unwrap().size(), egui::vec2(24., 24.));
}

#[cfg(test)]
#[test]
fn runtime_fields_render_defaults_and_keep_private_json_out_of_plain_controls() {
    use egui::{RawInput, epaint::Shape};
    let context = egui::Context::default();
    let toggle = json!({"key":"toggle","label":"Parallel requests","kind":"toggle","value":"1","default":"1"});
    let optional = json!({"key":"opt","label":"Optional timeout","kind":"integer","storage_kind":"optional_int","value":"","default":"","minimum":0,"maximum":120,"help":"Leave empty for no limit"});
    let mut enabled = String::from("1");
    let mut optional_value = String::new();
    let mut draw = |events| {
        let out = context.run(
            RawInput {
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.push_id("toggle", |ui| {
                        let _ = runtime_control(ui, &toggle, &mut enabled, true);
                    });
                    ui.push_id("opt", |ui| {
                        let _ = runtime_control(ui, &optional, &mut optional_value, true);
                    });
                });
            },
        );
        out.shapes
            .into_iter()
            .filter_map(|clipped| match clipped.shape {
                Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.visual_bounding_rect().center(),
                )),
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let rendered = draw(vec![]);
    assert_eq!(enabled, "1");
    assert!(rendered.contains_key("Parallel requests"));
    assert!(rendered.contains_key("Optional timeout"));
    assert!(
        rendered
            .keys()
            .any(|text| text.contains("Default: Enabled"))
    );
    assert_eq!(optional_value, "");
}

#[test]
fn runtime_rows_center_their_controls_flush_right_without_redoing_passes() {
    use egui::RawInput;
    use std::cell::Cell;
    let context = egui::Context::default();
    crate::install_style(&context);
    // A first pass at one point per pixel, then the 2x scale a Retina
    // window runs at: egui carries the 790x560 window over to it.
    let frame = |screen_rect| {
        context.run(
            RawInput {
                screen_rect,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.label("");
                });
            },
        )
    };
    frame(Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(1580., 1120.),
    )));
    context.set_pixels_per_point(2.0);
    frame(None);
    let help = "一条回答因路由撞到自身输出上限而最多可被续写的次数。每轮都是一次完整的上游调用，从已交付内容继续。设为 0 时保留路由留下的截断结果。";
    // (heading max_rect right, control rects of the last, real, layout)
    let seen = Cell::new(None);
    let mut discards = Vec::new();
    for _ in 0..6 {
        let out = context.run(RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                // The 790 pt window less the panel's margins.
                assert!(
                    (ui.available_width() - 774.).abs() < 1.,
                    "{}",
                    ui.available_width()
                );
                let row = ui.scope(|ui| {
                    runtime_row(
                        ui,
                        false,
                        |ui| {
                            ui.label("续写轮数上限");
                            ui.add(egui::Label::new(help).wrap());
                            seen.set(Some((ui.max_rect().right(), Vec::new())));
                        },
                        |ui| {
                            let (input, _) =
                                ui.allocate_exact_size(egui::vec2(96., 36.), egui::Sense::hover());
                            let (reset, _) = ui.allocate_exact_size(
                                egui::Vec2::splat(kit::TOOL_SIZE),
                                egui::Sense::hover(),
                            );
                            if let Some((right, mut rects)) = seen.take() {
                                rects.push(input);
                                rects.push(reset);
                                seen.set(Some((right, rects)));
                            }
                        },
                    );
                });
                let (heading_right, controls) = seen.take().expect("row laid out");
                let [input, reset] = [controls[0], controls[1]];
                // The controls keep their order and end at the row's
                // trailing edge, centred in its height.
                assert!(input.left() < reset.left(), "{input:?} {reset:?}");
                assert!(
                    (reset.right() - row.response.rect.right()).abs() < 0.5,
                    "{reset:?} vs {:?}",
                    row.response.rect
                );
                assert!(
                    (input.center().y - row.response.rect.center().y).abs() < 0.5,
                    "{input:?} vs {:?}",
                    row.response.rect
                );
                // The heading wraps beside the controls, not under them.
                assert!(
                    heading_right <= input.left(),
                    "{heading_right} vs {input:?}"
                );
                assert!(row.response.rect.height() > 40., "{:?}", row.response.rect);
            });
        });
        discards.push(out.platform_output.requested_discard());
    }
    assert!(!discards.iter().any(|d| *d), "{discards:?}");
}

/// Whether the request list has been scrolled to its end, within the
/// margin older rows start loading by. A list with nothing to scroll (or a
/// missing state) counts as at its end.
fn requests_at_end(offset: f32, viewport_height: f32, content_height: f32) -> bool {
    offset + viewport_height >= content_height - LOGS_LOAD_OLDER_MARGIN
}

#[test]
fn requests_load_older_by_themselves_once_the_list_reaches_its_end() {
    use egui::{Event, MouseWheelUnit, RawInput};

    // 40 rows overflow the pane; five fit in it.
    let log = |rows: usize, has_older: bool, page_rows: u64| {
        let records: Vec<Value> = (0..rows)
            .map(|index| json!({"time": format!("12-28 23:{index:02}:00")}))
            .collect();
        std::sync::Arc::new(json!({
            "tab": "requests",
            "available": true,
            "records": records,
            "line_count": rows,
            "filter": "",
            "limit": 10_000,
            "page_rows": page_rows,
            "has_older": has_older,
        }))
    };
    // Runs the page until the list has been scrolled to its end, and
    // reports whether an older page was asked for on the way.
    let scrolled_to_end =
        |log: std::sync::Arc<Value>, retry_at: Option<f64>, read_in_flight: Option<u64>| {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
            let mut settings = Settings::default();
            settings.log = Some(log);
            settings.log_last_poll = Some(100.);
            settings.logs_older_retry_at = retry_at;
            settings.logs_id = read_in_flight;
            let mut asked = false;
            for frame in 0..90 {
                let events = if frame == 0 {
                    vec![
                        Event::PointerMoved(egui::pos2(600., 400.)),
                        Event::MouseWheel {
                            unit: MouseWheelUnit::Point,
                            delta: egui::vec2(0., -2000.),
                            modifiers: egui::Modifiers::NONE,
                            phase: egui::TouchPhase::Move,
                        },
                    ]
                } else {
                    Vec::new()
                };
                let _ = ctx.run(
                    RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(990., 660.),
                        )),
                        time: Some(100. + frame as f64 * 0.016),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| settings.logs(ui, &mut api));
                    },
                );
                asked |= matches!(settings.logs_control_pending, Some((_, "logs.load_older")));
                if asked {
                    break;
                }
            }
            asked
        };

    // The end of a long list is out of view at first, so nothing is asked
    // for until the reader scrolls down to it.
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let mut settings = Settings::default();
    settings.log = Some(log(40, true, 300));
    settings.log_last_poll = Some(100.);
    let _ = ctx.run(
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(990., 660.),
            )),
            time: Some(100.),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| settings.logs(ui, &mut api));
        },
    );
    assert!(settings.logs_control_pending.is_none());

    assert!(scrolled_to_end(log(40, true, 300), None, None));
    // A list that fits in the pane is already showing its end.
    assert!(scrolled_to_end(log(5, true, 300), None, None));
    // Nothing older to load.
    assert!(!scrolled_to_end(log(40, false, 300), None, None));
    // The view limit is reached: the page cannot grow.
    assert!(!scrolled_to_end(log(40, true, 10_000), None, None));
    // A load that failed waits before it is tried again.
    assert!(!scrolled_to_end(log(40, true, 300), Some(200.), None));
    // While the refreshed list is on its way, the rows on screen are still
    // the old ones: the end they show must not ask for another page.
    assert!(!scrolled_to_end(log(40, true, 300), None, Some(7)));
    // The margin: within four rows of the end.
    assert!(requests_at_end(100., 400., 588.));
    assert!(!requests_at_end(100., 400., 589.));
}

#[test]
fn settings_text_field_is_centered_and_focuses_from_its_side_inset() {
    use egui::{Event, PointerButton, RawInput};

    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut value = String::new();
    let mut frame = |ctx: &egui::Context, events| {
        let mut measured = None;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640., 240.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response =
                        native_text_field(ui, "settings-test", &mut value, 220., true, "");
                    measured = Some((response.id, response.rect, response.has_focus()));
                });
            },
        );
        measured.expect("the test panel rendered")
    };
    let (id, rect, focused) = frame(&ctx, vec![]);
    assert!(!focused);
    assert!((rect.width() - 220.).abs() < 0.1, "{rect:?}");
    assert!(
        (rect.height() - crate::form::INPUT_HEIGHT).abs() < 0.1,
        "{rect:?}"
    );

    let side_inset = egui::pos2(rect.left() + 4., rect.center().y);
    let clicked = frame(
        &ctx,
        vec![
            Event::PointerMoved(side_inset),
            Event::PointerButton {
                pos: side_inset,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            Event::PointerButton {
                pos: side_inset,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert_eq!(clicked.0, id);
    assert!(clicked.2, "clicking the side inset should focus the editor");
}

#[test]
fn settings_picker_uses_compact_native_control_height() {
    use egui::RawInput;

    let context = egui::Context::default();
    let mut height = None;
    let _ = context.run(
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(320., 120.),
            )),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let picker = with_native_settings_picker(ui, |ui| {
                    egui::ComboBox::from_id_salt("settings-picker-size")
                        .selected_text("English")
                        .width(160.)
                        .show_ui(ui, |ui| {
                            ui.label("English");
                        })
                });
                height = Some(picker.response.rect.height());
            });
        },
    );
    assert_eq!(height, Some(20.));
}

#[test]
fn a_short_log_cell_states_its_long_form_under_the_pointer() {
    let row = json!({
        "client_surface": "openai-chat-completions",
        "upstream_surface": "anthropic-messages",
        "status": "refused",
        "reason": "no_available_deployment",
    });
    // The one cell this table abbreviates still answers in full on hover, and
    // a cell that only ever showed its own text declares no hover tip at all.
    assert_eq!(log_cell(&row, "protocol", true), "C→M");
    assert_eq!(
        log_cell_tooltip(&row, "requests", "protocol", true),
        "Chat → Messages"
    );
    // The status cell hovers to the row's detail, which is the same sentence
    // the detail column carries.
    assert_eq!(
        log_cell_tooltip(&row, "requests", "request_status", true),
        log_cell(&row, "detail", true)
    );
    assert!(log_cell_tooltip(&row, "requests", "time", true).is_empty());
    assert!(log_cell_tooltip(&row, "service", "protocol", true).is_empty());
}

#[test]
fn log_empty_surface_fills_the_pane_and_centers_its_sentence() {
    use egui::{RawInput, epaint::Shape};
    let context = egui::Context::default();
    crate::install_style(&context);
    let mut pane = None;
    let output = context.run(
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800., 400.),
            )),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                pane = Some(ui.available_rect_before_wrap());
                log_empty_surface(ui, "还没有日志条目。", false);
            });
        },
    );
    let pane = pane.expect("pane");
    let mut text = None;
    let mut bezel = None;
    for clipped in output.shapes {
        match clipped.shape {
            Shape::Text(shape) if shape.galley.text() == "还没有日志条目。" => {
                text = Some(shape.visual_bounding_rect());
            }
            Shape::Rect(shape) if shape.stroke.width > 0. => bezel = Some(shape.rect),
            _ => {}
        }
    }
    let text = text.expect("the sentence is drawn");
    let bezel = bezel.expect("the surface takes the separator bezel");
    assert!((bezel.width() - pane.width()).abs() < 1., "{bezel:?}");
    assert!((bezel.height() - pane.height()).abs() < 1., "{bezel:?}");
    // The ink of a full-width closing mark stops short of the line's advance,
    // so the drawn bounds sit a couple of points left of the layout center.
    assert!((text.center().x - bezel.center().x).abs() < 8., "{text:?}");
    assert!((text.center().y - bezel.center().y).abs() < 2., "{text:?}");
}

#[test]
fn a_log_cell_is_cut_with_an_ellipsis_only_when_the_column_cannot_hold_it() {
    use egui::RawInput;
    let context = egui::Context::default();
    crate::install_style(&context);
    let mut measured = None;
    let _ = context.run(
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400., 200.),
            )),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let fits = log_cell_galley(ui, "success".into(), 90., egui::Color32::BLACK);
                let cut = log_cell_galley(
                    ui,
                    "deepseek-v4.1-flash-1214".into(),
                    90.,
                    egui::Color32::BLACK,
                );
                let roomy = log_cell_galley(
                    ui,
                    "deepseek-v4.1-flash-1214".into(),
                    260.,
                    egui::Color32::BLACK,
                );
                measured = Some((
                    fits.elided,
                    cut.elided,
                    roomy.elided,
                    cut.rows.len(),
                    cut.job.wrap.overflow_character,
                ));
            });
        },
    );
    let (fits, cut, roomy, rows, character) = measured.expect("cell galleys");
    assert!(!fits);
    assert!(cut);
    assert!(!roomy);
    assert_eq!(rows, 1);
    assert_eq!(character, Some('…'));
}

#[test]
fn request_log_shows_actual_stream_dispatch() {
    let mut row = json!({"stream":false,"status":"pending"});
    assert_eq!(log_cell(&row, "mode", false), "非流式");
    row["upstream_stream"] = json!(true);
    assert_eq!(log_cell(&row, "mode", false), "非流式→流式");
    assert_eq!(log_cell(&row, "mode", true), "JSON→Stream");
    row["upstream_format"] = json!("json");
    assert!(log_cell(&row, "detail", false).contains("上游返回 JSON"));
    row["upstream_format"] = json!("sse");
    assert!(log_cell(&row, "detail", false).contains("上游返回 SSE"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn log_tab_switch_does_not_outline_replaced_widgets() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let mut settings = Settings::default();
    let mut table_bounds = None;
    for tab in [
        "requests",
        "service",
        "actions",
        "requests",
        "recovery",
        "online-usage",
        "scheduled-tasks",
        "route-trace",
    ] {
        settings.open_logs_tab(tab);
        settings.logs_id = Some(42);
        api.insert_test_reply(
            42,
            Ok(json!({"revision":1, "log":{"tab":tab,"records":vec![json!({"status":"ok"}); 32]}})),
        );
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(782., 540.),
                )),
                ..Default::default()
            },
            |ui| settings.logs(ui, &mut api),
        );
        let mut bounds = egui::Rect::NOTHING;
        for shape in output.shapes {
            if let egui::Shape::Rect(rect) = shape.shape {
                if rect.stroke.width > 0. && rect.rect.height() > 300. {
                    bounds = bounds.union(rect.rect);
                }
                assert_ne!(
                    rect.stroke.color,
                    egui::Color32::RED,
                    "{tab}: {:?}",
                    rect.rect
                );
            }
        }
        assert!(bounds.is_positive(), "{tab}");
        if tab != "scheduled-tasks" {
            assert_eq!(bounds, *table_bounds.get_or_insert(bounds), "{tab}");
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn online_usage_empty_poll_stays_quiet_until_manual_refresh() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let mut settings = Settings::default();
    settings.open_logs_tab("online-usage");
    settings.log = Some(json!({"tab":"online-usage", "records":[]}).into());
    settings.logs_id = Some(42);
    for manual in [false, true] {
        settings.online_usage_pending_action = manual.then_some("logs.refresh_online_usage");
        let output = ctx.run_ui(Default::default(), |ui| settings.logs(ui, &mut api));
        let reading = output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.text().starts_with("Reading relay usage") || text.galley.text().starts_with("正在读取中转站用量")));
        assert_eq!(reading, manual);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn request_table_caches_only_visible_cells_and_refreshes_same_indices() {
    use egui::cache::CacheTrait;
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let mut settings = Settings::default();
    for (revision, model) in [(1, "before"), (2, "after")] {
        let mut records = vec![Value::Null; 10_000];
        records[0] = json!({"cache_write_tokens": 15});
        records[9999] = json!({"public_model":model});
        settings.logs_id = Some(42);
        api.insert_test_reply(
            42,
            Ok(json!({"revision":revision, "log":{"tab":"requests","records":records}})),
        );
        for _ in 0..2 {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(990., 660.),
                    )),
                    ..Default::default()
                },
                |ui| settings.logs(ui, &mut api),
            );
            assert!(output.shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == model)));
            assert!(
                settings
                    .log_layout_columns
                    .iter()
                    .any(|column| column.2 == "cache")
            );
            let count = settings.log_cells.as_ref().unwrap().len();
            assert!((1..=24 * settings.log_layout_columns.len()).contains(&count));
        }
    }
}

// A poll that brings rows with longer values than the page the columns were
// fitted to must widen them; otherwise the new cells stay cut ("已…") until
// the reader leaves the tab or resizes the window. Rows that are short again
// must not narrow them, or the widths breathe with every poll.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn request_columns_widen_for_new_rows_and_hold_there() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let mut settings = Settings::default();
    let row = |key: &str| {
        json!({
            "time": "12-29 13:23:43",
            "status": "success",
            "public_model": "default-chat",
            "upstream_model": "chat-model",
            "provider": "default",
            "api_key_name": key,
        })
    };
    let run = |settings: &mut Settings, api: &mut Api, id: u64, records: Vec<Value>| {
        settings.logs_id = Some(id);
        api.insert_test_reply(
            id,
            Ok(json!({"revision": id, "log": {"tab": "requests", "records": records}})),
        );
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1710., 1008.),
                )),
                ..Default::default()
            },
            |ui| settings.logs(ui, api),
        )
    };
    let key_width = |settings: &Settings| {
        settings
            .log_layout_columns
            .iter()
            .find(|column| column.2 == "key_name")
            .map(|column| column.1)
            .unwrap_or_default()
    };
    run(&mut settings, &mut api, 1, vec![row("default"); 3]);
    let fitted_to_short_keys = key_width(&settings);
    let output = run(
        &mut settings,
        &mut api,
        2,
        vec![row("default"), row("default"), row("long-configured")],
    );
    assert!(
        key_width(&settings) > fitted_to_short_keys,
        "the key column grows for the new row: {} -> {}",
        fitted_to_short_keys,
        key_width(&settings)
    );
    let elided = output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == "long-configured" => {
                Some(text.galley.elided)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(elided, vec![false], "the new key name shows in full");
    let widened = key_width(&settings);
    run(&mut settings, &mut api, 3, vec![row("default"); 3]);
    assert_eq!(
        key_width(&settings),
        widened,
        "short rows keep the width the long row needed"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn open_trace_detail_is_drawn_while_the_next_snapshot_is_grouping() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    api.snapshot = json!({"language":"en"}).into();
    let mut settings = Settings::default();
    settings.open_logs_tab("route-trace");
    settings.log = Some(json!({"tab":"route-trace", "records":[]}).into());
    settings.logs_id = Some(42);
    let (_tx, rx) = std::sync::mpsc::channel();
    settings.route_trace_scroll.pending = Some((true, rx));
    settings.show_log_detail(json!({"status":"ok"}), 0);
    for _ in 0..3 {
        let _ = ctx.run_ui(Default::default(), |ui| settings.logs(ui, &mut api));
        assert!(settings.log_detail_open);
        assert!(settings.log_detail_text.is_some());
    }
}

#[test]
fn log_explorers_stack_without_losing_the_detail_pane() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let trace = RouteTraceRequest {
        time: "12-30 09:15:40".into(),
        model: "long-model-variant-2026".repeat(4),
        attempts: vec![],
        rows: vec![],
        route_summary: "upstream".repeat(10),
        outcome: "succeeded".into(),
    };
    let log = json!({"records":[{"id":"test", "history":[{
        "started_at":"12-30 09:15:40", "finished_at":"12-30 09:15:55", "outcome":"succeeded", "succeeded":77, "failed":0, "skipped":2
    }]}]});
    for en in [false, true] {
        for width in [296., 351., 660., 782., 990.] {
            for tasks in [true, false] {
                let mut settings = Settings::default();
                let size = egui::vec2(width, 630.);
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                };
                let output = ctx.run_ui(input, |ui| {
                    if tasks {
                        settings.scheduled_tasks_log(ui, &log, en);
                    } else {
                        settings.route_trace_log(ui, std::slice::from_ref(&trace), en);
                    }
                    assert!(
                        ui.min_rect().width() <= width + 1.,
                        "{en} {tasks} {width}: {:?}",
                        ui.min_rect()
                    );
                    assert!(
                        ui.min_rect().height() <= size.y + 1.,
                        "{en} {tasks} {width}: {:?}",
                        ui.min_rect()
                    );
                });
                if tasks && !en && width == 782. {
                    let position = |label: &str| {
                        output
                            .shapes
                            .iter()
                            .find_map(|shape| match &shape.shape {
                                egui::Shape::Text(t) if t.galley.text() == label => Some(t.pos),
                                _ => None,
                            })
                            .unwrap_or_else(|| panic!("missing {label}"))
                    };
                    let status = position("状态");
                    let interval = position("执行间隔");
                    let next = position("下次执行");
                    assert!(interval.x - status.x > 120. && next.x - interval.x > 120.);
                    assert!((status.y - next.y).abs() <= 1., "facts must share a row");
                    assert!(position("处理统计").x > position("结果").x);
                }
                let label = match (tasks, en) {
                    (true, true) => "Recent Runs",
                    (true, false) => "近期执行记录",
                    (false, true) => "Routes involved",
                    (false, false) => "参与线路",
                };
                let pos = output
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t)
                            if t.galley.text() == label && s.clip_rect.contains(t.pos) =>
                        {
                            Some(t.pos)
                        }
                        _ => None,
                    })
                    .expect("visible detail heading");
                if width < kit::WorkspaceLayout::SPLIT_WIDTH {
                    assert!(pos.y > 158. && pos.x < 80., "{pos:?}");
                } else {
                    assert!(pos.x > 252., "{pos:?}");
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn online_usage_pager_fits_its_reserved_height_and_keeps_total_pages() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let mut settings = Settings::default();
    settings.open_logs_tab("online-usage");
    settings.log = Some(json!({"tab":"online-usage", "page":2,"page_count":132,"remaining":130,"page_rows":1000, "records":[]}).into());
    settings.online_usage_page_draft = "2".into();
    settings.logs_id = Some(42);
    for language in ["zh-Hans", "en"] {
        api.snapshot = json!({"language":language}).into();
        for width in [256., 296., 351., 659., 660., 920.] {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 620.));
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    settings.logs(ui, &mut api);
                    assert!(
                        ui.min_rect().width() <= width + 1.,
                        "{language} {width}: {:?}",
                        ui.min_rect()
                    );
                },
            );
            assert!(output.shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "/ 132")));
        }
    }
}

#[test]
fn scheduled_history_only_paints_visible_runs() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut settings = Settings::default();
    let history = vec![json!({"outcome":"succeeded"}); 1000];
    let log = json!({"records":[{"id":"test", "history":history}]});
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(990., 660.),
            )),
            ..Default::default()
        },
        |ui| {
            settings.scheduled_tasks_log(ui, &log, true);
        },
    );
    let painted = output.shapes.iter().filter(|shape| {
        matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Succeeded")
    }).count();
    assert!((1..=23).contains(&painted), "painted {painted} runs");
}

#[test]
fn request_log_columns_fit_content_and_keep_original_floors() {
    use egui::RawInput;
    let rows = vec![json!({
        "time": "12-21 21:18:50",
        "protocol": "responses",
        "stream": true,
        "public_model": "deepseek-v4.1-flash",
        "upstream_model": "deepseek-v4.1-flash-1214",
        "provider": "hanbao",
        "api_key_name": "default",
        "status": "success",
        "time_to_first_token_ms": 5500,
        "duration_ms": 6100,
        "usage": {"output_tokens": 250},
        "cache_read_tokens": 409,
        "prompt_tokens": 410
    })];
    let context = egui::Context::default();
    crate::install_style(&context);
    let mut widths = None;
    let _ = context.run(
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(790., 600.),
            )),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let columns =
                    fit_log_columns(ui, log_columns("requests", false, &rows), &rows, false);
                assert_eq!(columns[4].2, "request_status");
                assert_eq!(columns[5].0, "密钥名");
                widths = Some(
                    columns
                        .into_iter()
                        .map(|(_, width, _)| width)
                        .collect::<Vec<_>>(),
                );
            });
        },
    );
    let widths = widths.expect("columns");
    assert_eq!(widths[0], 120.);
    assert_eq!(&widths[6..8], &[56., 88.]);
    assert!((140. ..=150.).contains(&widths[1]));
    assert!((140. ..=150.).contains(&widths[2]));
    assert!(widths[5] <= 144.);
}

#[test]
fn request_selection_follows_the_record_across_new_rows_and_status_updates() {
    let old = json!({"records":[{"request_id":"a","status":"pending"}]});
    let new = json!({"records":[{"request_id":"a","status":"ok"},{"request_id":"b"}]});
    assert_eq!(refreshed_request_selection(&old, &new, 0), Some(1));
    assert_eq!(refreshed_request_selection(&new, &old, 0), None);
}

#[test]
fn token_speed_uses_the_upstream_generation_window_and_rejects_buffered_bursts() {
    let record = json!({
        "time_to_first_token_ms": 43708,
        "duration_ms": 43714,
        "token_generation_start_ms": 200,
        "token_generation_end_ms": 12000,
        "usage": {"output_tokens": 1000}
    });
    assert_eq!(log_cell(&record, "speed", false), "84.7");
    let burst = json!({
        "token_generation_start_ms": 200,
        "token_generation_end_ms": 206,
        "usage": {"output_tokens": 256}
    });
    assert_eq!(log_cell(&burst, "speed", false), "—");
    let incomplete = json!({
        "time_to_first_token_ms": 43708,
        "duration_ms": 43714,
        "token_generation_start_ms": 200,
        "usage": {"output_tokens": 256}
    });
    assert_eq!(log_cell(&incomplete, "speed", false), "—");
    let legacy = json!({
        "time_to_first_token_ms": 43708,
        "duration_ms": 43714,
        "usage": {"output_tokens": 256}
    });
    assert_eq!(log_cell(&legacy, "speed", false), "—");
}

#[test]
fn log_detail_starts_with_the_same_summary_as_its_table_column() {
    let record = json!({
        "status": "failed",
        "detail": "route refused",
        "message": "fallback reason"
    });
    let text = log_detail_text(&record, 0, Some("requests"), true);
    assert!(text.starts_with("DETAIL: "), "{text}");
    let summary = text
        .strip_prefix("DETAIL: ")
        .unwrap()
        .split("\n\nOriginal log record:\n")
        .next()
        .unwrap();
    assert_eq!(summary, log_cell(&record, "detail", true));
    assert!(text.ends_with(&serde_json::to_string_pretty(&record).unwrap()));
    let service = json!({"detail": "service stopped"});
    let text = log_detail_text(&service, 0, Some("service"), false);
    assert!(text.starts_with(&format!(
        "详情：{}\n\n日志原文：\n",
        log_cell(&service, "detail_service", false)
    )));
}

#[cfg(test)]
#[test]
fn general_web_address_is_underlined_and_interactive() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let rect = std::cell::Cell::new(egui::Rect::NOTHING);
    let run = |pointer: Option<egui::Pos2>| {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(260., 60.),
                )),
                events: pointer
                    .map(|point| vec![egui::Event::PointerMoved(point)])
                    .unwrap_or_default(),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = general_web_address_link(ui, "http://127.0.0.1:12390/ui");
                    rect.set(response.rect);
                });
            },
        );
        let (color, underline) = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(shape) if shape.galley.text() == "http://127.0.0.1:12390/ui" => {
                    Some((
                        shape
                            .override_text_color
                            .unwrap_or(shape.galley.job.sections[0].format.color),
                        shape.galley.job.sections[0].format.underline.width,
                    ))
                }
                _ => None,
            })
            .expect("the address text should be painted");
        (color, underline, output.platform_output.cursor_icon)
    };

    let (color, underline, cursor) = run(None);
    assert_eq!(color, ctx.tokens().primary);
    assert!(underline > 0.);
    assert_eq!(cursor, egui::CursorIcon::Default);

    let (_, _, hover_cursor) = run(Some(rect.get().center()));
    assert_eq!(hover_cursor, egui::CursorIcon::PointingHand);
}

#[cfg(test)]
#[test]
fn action_timestamps_use_the_clock_today_and_the_date_once_older() {
    let now = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .expect("clock")
        .as_millis();
    let today = format_action_timestamp(&format!("{now}"));
    assert_eq!(today.len(), 5, "{today}");
    assert_eq!(today.as_bytes()[2], b':', "{today}");
    let older = format_action_timestamp("946684800000");
    assert_eq!(older.len(), 11, "{older}");
    assert_eq!(older.as_bytes()[5], b' ', "{older}");
    assert_eq!(format_action_timestamp("not a time"), "not a time");
}

#[test]
fn log_times_use_the_local_zone_for_display_and_ranges() {
    let raw = "2026-12-28T11:23:34.238Z";
    let utc = chrono::DateTime::parse_from_rfc3339(raw).unwrap();
    let local = utc.with_timezone(&chrono::Local);
    let shown = local.format("%m-%d %H:%M:%S").to_string();
    for row in [
        json!({"ts":raw}),
        json!({"timestamp":"2026-12-28T19:23:34.238+08:00"}),
        json!({"time":"2026-12-28 19:23:34.238+0800"}),
        json!({"time":utc.timestamp_millis()}),
        json!({"ts":utc.timestamp()}),
        json!("[2026-12-28T11:23:34.238Z] event"),
        json!("Updated 2026-12-28 11:23:34Z event"),
    ] {
        assert_eq!(log_cell(&row, "time", false), shown);
    }
    assert_eq!(
        parse_log_range_time(&local.format("%Y-%m-%d %H:%M:%S").to_string(), false),
        Some(utc.timestamp() * 1000)
    );
    assert_eq!(
        local_day_start_ms(utc.timestamp_millis()),
        parse_log_range_time(&local.date_naive().to_string(), false)
    );
    assert_eq!(parse_log_range_time("2026-02-30", false), None);
}

#[cfg(test)]
#[test]
fn log_history_pages_leave_newest_at_the_top() {
    let mut log = json!({"records":[{"id":1},{"id":2}]});
    assert_eq!(newest_log_rows(&log).next().unwrap()["id"], 2);
    log["records"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"id":0}));
    assert_eq!(
        newest_log_rows(&log)
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [2, 1, 0]
    );
}

#[cfg(test)]
#[test]
fn requests_cache_column_appears_only_when_a_page_states_cache_usage() {
    let plain = vec![json!({"status": "success", "usage": {"input_tokens": 100}})];
    assert!(
        !log_columns("requests", true, &plain)
            .iter()
            .any(|(_, _, field)| *field == "cache")
    );

    let measured = vec![json!({
        "status": "success",
        "usage": {"input_tokens": 100},
        "cache_read_tokens": 25
    })];
    let columns = log_columns("requests", true, &measured);
    let cache = columns
        .iter()
        .position(|(_, _, field)| *field == "cache")
        .expect("cache share adds its column");
    assert_eq!(columns[cache + 1].2, "detail");
    assert_eq!(log_cell(&measured[0], "cache", true), "25%");
}

#[cfg(test)]
#[test]
fn requests_cache_cell_distinguishes_zero_missing_and_in_progress() {
    let zero = json!({
        "status":"success",
        "usage":{"input_tokens":100,"cache_read_tokens":0,"cache_write_tokens":0}
    });
    let missing = json!({"status":"success","usage":{"input_tokens":100}});
    let pending = json!({"status":"pending","usage":{"input_tokens":100}});
    assert_eq!(log_cell(&zero, "cache", true), "0%");
    assert_eq!(log_cell(&missing, "cache", true), "—");
    assert_eq!(log_cell(&pending, "cache", true), "");

    let columns = log_columns("requests", true, &[zero.clone(), missing.clone()]);
    assert!(columns.iter().any(|(_, _, field)| *field == "cache"));
    assert_eq!(log_cell(&missing, "cache", true), "—");
}

#[cfg(test)]
#[test]
fn recovery_details_translate_every_structured_field_and_drop_bad_units() {
    let raw = "attempt=2 · timeout=30s · cooldown=12s · failures=3 · retry=5s · reason=rate_limit";
    assert_eq!(
        recovery_detail_label(raw, true),
        "Attempt 2 | Attempt budget 30s | Cooldown 12s | 3 consecutive failed attempts | Poll interval 5s | Rate limited"
    );
    assert_eq!(
        recovery_detail_label(raw, false),
        "第 2 次尝试 | 本次尝试上限 30 秒 | 冷却 12 秒 | 连续 3 次尝试失败 | 轮询间隔 5 秒 | 触发速率限制"
    );
    assert_eq!(
        recovery_detail_label("timeout=30 · failures=abc · cooldown=4 · retry=2", true),
        ""
    );
    assert_eq!(
        recovery_detail_label("reason=upstream_channel_refused", false),
        "站点通道拒绝"
    );
}

#[cfg(test)]
#[test]
fn webdav_remote_filename_is_aligned_with_the_input_column() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    for language in ["en", "zh-Hans"] {
        let dav = json!({
            "enabled":false,
            "url":"https://dav.example/folder",
            "username":"test-user",
            "remote_name":"young-router-config.json",
            "sync_interval_minutes":30,
            "timeout_seconds":30
        });
        api.snapshot = json!({"language":language,"domains":{"webdav":dav}}).into();
        let mut settings = Settings::default();
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600., 800.),
                )),
                ..Default::default()
            },
            |ui| settings.webdav_form(ui, &mut api),
        );
        let left = |value: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == value => Some(text.pos.x),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {value}"))
        };
        assert!(
            (left("https://dav.example/folder") - left("young-router-config.json") - 8.).abs()
                <= 1.,
            "{language}: URL {}, filename {}",
            left("https://dav.example/folder"),
            left("young-router-config.json")
        );
    }
}

#[test]
fn webdav_conflict_rows_use_remote_as_baseline_and_preserve_content() {
    let rows = webdav_conflict_rows(
        "shared: true\nlocal-only: yes\n",
        "shared: true\nremote-only: yes\n",
    );
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].kind, ConflictDiffKind::Context);
    assert_eq!(
        (rows[0].remote_line, rows[0].local_line),
        (Some(1), Some(1))
    );
    assert_eq!(rows[1].kind, ConflictDiffKind::Added);
    assert_eq!((rows[1].remote_line, rows[1].local_line), (None, Some(2)));
    assert_eq!(rows[2].kind, ConflictDiffKind::Removed);
    assert_eq!((rows[2].remote_line, rows[2].local_line), (Some(2), None));
    assert_eq!(rows[1].text, "local-only: yes");
    assert_eq!(rows[2].text, "remote-only: yes");
    assert_eq!(rows[3].kind, ConflictDiffKind::Context);
    assert_eq!(
        (rows[3].remote_line, rows[3].local_line),
        (Some(3), Some(3))
    );
    assert!(rows[3].text.is_empty());

    let middle = webdav_conflict_rows(
        "first\nlocal change\nlast\n",
        "first\nremote change\nlast\n",
    );
    assert_eq!(middle.len(), 5);
    assert_eq!(middle[3].kind, ConflictDiffKind::Context);
    assert_eq!(middle[3].text, "last");
    assert_eq!(
        (middle[3].remote_line, middle[3].local_line),
        (Some(3), Some(3))
    );
    let empty = webdav_conflict_rows("", "");
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].kind, ConflictDiffKind::Context);
    assert!(empty[0].text.is_empty());
}

#[cfg(test)]
#[test]
fn webdav_conflict_summary_splits_hunks_and_uses_side_specific_ranges() {
    let rows = webdav_conflict_rows(
        "a\nlocal one\nb\nlocal two\nc\n",
        "a\nremote one\nb\nremote two\nc\n",
    );
    let hunks = webdav_conflict_hunks(&rows);
    assert_eq!(hunks.len(), 2);
    assert_eq!(hunks[0].kind, ConflictDiffHunkKind::Changed);
    assert_eq!(hunks[0].range, "L2");
    assert_eq!(hunks[0].before, ["remote one"]);
    assert_eq!(hunks[0].after, ["local one"]);
    assert_eq!(hunks[1].kind, ConflictDiffHunkKind::Changed);
    assert_eq!(hunks[1].range, "L4");
    assert_eq!(hunks[1].before, ["remote two"]);
    assert_eq!(hunks[1].after, ["local two"]);
    assert_eq!(hunks.iter().map(|hunk| hunk.changed).sum::<usize>(), 2);

    let added = webdav_conflict_hunks(&webdav_conflict_rows("a\nb\n", "a\n"));
    assert_eq!(added[0].kind, ConflictDiffHunkKind::Added);
    assert_eq!(added[0].range, "L2");
    assert_eq!(added[0].added, 1);
    assert!(added[0].before.is_empty());

    let deleted = webdav_conflict_hunks(&webdav_conflict_rows("a\n", "a\nb\n"));
    assert_eq!(deleted[0].kind, ConflictDiffHunkKind::Deleted);
    assert_eq!(deleted[0].range, "L2");
    assert_eq!(deleted[0].deleted, 1);
    assert!(deleted[0].after.is_empty());
}

#[cfg(test)]
#[test]
fn webdav_conflict_uses_the_original_file_language_and_syntax_highlighting() {
    assert_eq!(
        webdav_conflict_language("relay_accounts"),
        crate::assistant::EditorLanguage::Json
    );
    assert_eq!(
        webdav_conflict_language("disabled_models"),
        crate::assistant::EditorLanguage::Yaml
    );
    assert_eq!(
        webdav_conflict_language("config"),
        crate::assistant::EditorLanguage::Yaml
    );

    let json_source = r#"{"account":"relay"}"#;
    let json = crate::assistant::syntax_layout_job(
        json_source,
        webdav_conflict_language("relay_accounts"),
        400.,
    );
    assert!(json.sections.iter().any(|section| {
        &json_source[section.byte_range.clone()] == r#""account""#
            && section.format.color == egui::Color32::from_rgb(49, 132, 149)
    }));
    assert!(json.sections.iter().any(|section| {
        &json_source[section.byte_range.clone()] == "\"relay\""
            && section.format.color == egui::Color32::from_rgb(3, 106, 7)
    }));

    let yaml_source = "providers: {}";
    let yaml =
        crate::assistant::syntax_layout_job(yaml_source, webdav_conflict_language("config"), 400.);
    assert!(yaml.sections.iter().any(|section| {
        &yaml_source[section.byte_range.clone()] == "providers"
            && section.format.color == egui::Color32::from_rgb(0, 22, 142)
    }));
}

#[cfg(test)]
#[test]
fn webdav_conflict_footer_reports_state_and_recorded_time() {
    let now = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .expect("clock")
        .as_millis()
        .to_string();
    let time = format_action_timestamp(&now);
    assert_eq!(
        webdav_conflict_footer(true, true, false, None, false, &now),
        "Reading both sides…"
    );
    assert_eq!(
        webdav_conflict_footer(true, false, true, None, true, &now),
        "Syncing…"
    );
    assert_eq!(
        webdav_conflict_footer(false, false, true, None, true, &now),
        "正在同步…"
    );
    assert_eq!(
        webdav_conflict_footer(true, false, false, None, true, &now),
        format!("+ local only    − remote only  ·  Compared at {time}")
    );
    assert_eq!(
        webdav_conflict_footer(false, false, false, None, false, &now),
        webdav_conflict_unavailable(false)
    );
    assert_eq!(
        webdav_conflict_footer(true, false, false, Some("choose failed"), true, &now),
        "choose failed"
    );
}

#[cfg(test)]
#[test]
fn route_trace_totals_count_the_filtered_events_and_show_newest_request_first() {
    let log = json!({"records":[
        {"request_id":"alpha", "time":"2026-12-21T10:00:00Z", "model":"one", "route":{"provider":"p", "upstream_model":"u", "deployment_id":"d1"}},
        {"request_id":"beta", "time":"2026-12-21T10:00:01Z", "model":"two", "route":{"provider":"p", "upstream_model":"u", "deployment_id":"d2"}}
    ]});
    assert_eq!(
        route_trace_totals(&log, true, route_trace_requests(&log, true).len()),
        "Requests: 2 · Trace events: 2"
    );
    let mut scroll = RouteTraceScrollState::default();
    let ctx = egui::Context::default();
    let log = std::sync::Arc::new(log);
    let mut grouped = |en| {
        let start = std::time::Instant::now();
        loop {
            if let Some(rows) = scroll.grouped_requests(&log, en, &ctx).unwrap() {
                break rows;
            }
            assert!(start.elapsed().as_secs() < 5);
            std::thread::yield_now();
        }
    };
    let first = grouped(true);
    assert_eq!(first[0].model, "two");
    assert!(std::sync::Arc::ptr_eq(&first, &grouped(true)));
    assert!(!std::sync::Arc::ptr_eq(&first, &grouped(false)));
    let filtered = json!({"records":[log["records"][0]]});
    assert_eq!(
        route_trace_totals(
            &filtered,
            false,
            route_trace_requests(&filtered, false).len()
        ),
        "1 个请求 · 1 条跟踪事件"
    );
}

#[cfg(test)]
#[test]
fn route_trace_tab_reuses_completed_groups_only_for_its_snapshot() {
    let mut settings = Settings::default();
    settings.open_logs_tab("route-trace");
    let log = json!({"tab":"route-trace", "records":[{"request_id":"one"}]});
    let rows = std::sync::Arc::new(route_trace_requests(&log, false));
    settings.log = Some(log.into());
    settings.log_revision = Some(17);
    settings.route_trace_scroll.grouped = Some((false, rows.clone()));
    settings.switch_log_tab("route-trace", "actions");
    assert!(settings.route_trace_scroll.grouped.is_none());
    settings.switch_log_tab("actions", "route-trace");
    assert_eq!(settings.log_revision, Some(17));
    let restored = settings
        .route_trace_scroll
        .grouped_requests(
            settings.log.as_ref().unwrap(),
            false,
            &egui::Context::default(),
        )
        .unwrap()
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&rows, &restored));
    settings.open_logs_tab("route-trace");
    assert!(settings.route_trace_scroll.grouped.is_none());
}

#[test]
fn route_trace_visible_requests_wait_for_scroll_idle() {
    fn request(model: &str) -> RouteTraceRequest {
        RouteTraceRequest {
            time: String::new(),
            model: model.into(),
            attempts: Vec::new(),
            rows: Vec::new(),
            route_summary: String::new(),
            outcome: String::new(),
        }
    }

    let mut state = RouteTraceScrollState::default();
    assert_eq!(
        state.requests_for_frame(vec![request("one")].into(), 1.0)[0].model,
        "one"
    );
    assert!(state.observe_timeline_scroll(egui::vec2(0., 20.), 1.0));
    assert_eq!(
        state.requests_for_frame(vec![request("two")].into(), 1.05)[0].model,
        "one"
    );
    assert_eq!(
        state.requests_for_frame(vec![request("three")].into(), 1.10)[0].model,
        "one"
    );
    assert!(state.observe_timeline_scroll(egui::vec2(0., 30.), 1.10));
    assert_eq!(
        state.requests_for_frame(vec![request("four")].into(), 1.20)[0].model,
        "one"
    );
    assert_eq!(
        state.requests_for_frame(vec![request("four")].into(), 1.251)[0].model,
        "four"
    );
    assert_eq!(
        state.requests_for_frame(vec![request("five")].into(), 1.30)[0].model,
        "five"
    );
    state.reset();
    assert_eq!(
        state.requests_for_frame(vec![request("after-reset")].into(), 2.0)[0].model,
        "after-reset"
    );
    assert!(!state.scrolling);
    assert!(state.idle_at.is_none());

    let mut sidebar = RouteTraceScrollState::default();
    let _ = sidebar.requests_for_frame(vec![request("first")].into(), 1.0);
    assert!(sidebar.observe_sidebar_scroll(egui::vec2(0., 12.), 1.0));
    assert_eq!(
        sidebar.requests_for_frame(vec![request("second")].into(), 1.05)[0].model,
        "first"
    );
    assert!(!sidebar.observe_timeline_scroll(egui::Vec2::ZERO, 1.05));
}

#[cfg(test)]
#[test]
fn deep_link_log_tabs_reset_the_view_and_unknown_tabs_return_to_requests() {
    let mut settings = Settings::default();
    settings.tab = 4;
    settings.filter = "stale".into();
    settings.log = Some(std::sync::Arc::new(json!({"records": []})));
    settings.log_error = Some("old error".into());
    settings.log_filter_queued = true;
    settings.log_filter_changed_at = Some(3.);
    settings.log_selected = Some(2);
    settings.log_run_selected = Some(1);
    settings.log_detail = Some(json!({"row": 2}));
    settings.online_usage_pending_source = Some("relay".into());
    settings.online_usage_pending_action = Some("refresh");
    settings.log_last_poll = Some(7.);

    settings.open_logs_tab("online-usage");
    assert_eq!(settings.tab, 5);
    assert!(settings.filter.is_empty());
    assert!(settings.log.is_none());
    assert!(settings.log_error.is_none());
    assert!(!settings.log_filter_queued);
    assert!(settings.log_filter_changed_at.is_none());
    assert!(settings.log_selected.is_none());
    assert!(settings.log_run_selected.is_none());
    assert!(settings.log_detail.is_none());
    assert!(settings.online_usage_pending_source.is_none());
    assert!(settings.online_usage_pending_action.is_none());
    assert!(settings.log_last_poll.is_none());

    settings.open_logs_tab("not-a-tab");
    assert_eq!(settings.tab, 0);

    settings.open_webdav_settings();
    assert!(settings.webdav_open);
}

#[cfg(test)]
#[test]
fn webdav_conflict_editor_menu_uses_the_original_read_only_entries() {
    use egui::{Event, PointerButton, RawInput};

    fn texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    texts(shape, out);
                }
            }
            _ => {}
        }
    }

    fn text_center(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == needle => {
                Some(text.visual_bounding_rect().center())
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| text_center(shape, needle)),
            _ => None,
        }
    }

    fn draw(
        context: &egui::Context,
        text: &mut String,
        id: egui::Id,
        area: &std::cell::Cell<egui::Rect>,
        events: Vec<Event>,
    ) -> egui::FullOutput {
        context.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(480., 300.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = egui::TextEdit::multiline(text)
                        .id(id)
                        .interactive(true)
                        .show(ui)
                        .response;
                    area.set(response.rect);
                    webdav_conflict_editor_menu(&response, id, text, true);
                });
            },
        )
    }

    let context = egui::Context::default();
    let id = egui::Id::new("webdav-conflict-menu-test-editor");
    let mut text = "alpha\nbeta\n".to_owned();
    let area = std::cell::Cell::new(egui::Rect::NOTHING);
    let _ = draw(&context, &mut text, id, &area, vec![]);
    let point = area.get().center();
    let output = draw(
        &context,
        &mut text,
        id,
        &area,
        vec![
            Event::PointerMoved(point),
            Event::PointerButton {
                pos: point,
                button: PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            Event::PointerButton {
                pos: point,
                button: PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let follow_up = draw(&context, &mut text, id, &area, vec![]);
    let mut labels = Vec::new();
    for clipped in output.shapes.iter().chain(follow_up.shapes.iter()) {
        texts(&clipped.shape, &mut labels);
    }
    for label in ["Undo", "Redo", "Cut", "Copy", "Paste", "Select all"] {
        assert!(
            labels.contains(&label.to_owned()),
            "missing {label}: {labels:?}"
        );
    }
    let ordered = ["Undo", "Redo", "Cut", "Copy", "Paste", "Select all"]
        .map(|label| labels.iter().position(|text| text == label).expect("label"));
    assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]));

    let select_all = follow_up
        .shapes
        .iter()
        .find_map(|clipped| text_center(&clipped.shape, "Select all"))
        .expect("Select all item");
    let _ = draw(
        &context,
        &mut text,
        id,
        &area,
        vec![
            Event::PointerMoved(select_all),
            Event::PointerButton {
                pos: select_all,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            Event::PointerButton {
                pos: select_all,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let range = egui::TextEdit::load_state(&context, id)
        .expect("editor state")
        .cursor
        .char_range()
        .expect("cursor range");
    assert_eq!(range.as_sorted_char_range(), 0..text.chars().count());
}
