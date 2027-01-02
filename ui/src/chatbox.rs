//! Session-owned app chat. This view sends text and opaque confirmation tokens,
//! never assistant/tool history or an IPC action assembled from model output.

mod files;
mod tasks;

use crate::{SemiboldText, api::Api, kit, theme::ThemeTokens};
use eframe::egui::{self, RichText, Vec2};
use serde_json::{Value, json};
use shadcn_egui::{components::icon::paint_icon, icons::lucide, style::Rung};
use std::{collections::HashSet, sync::Arc, time::Duration};
use web_time::Instant;

const POLL_INTERVAL: Duration = Duration::from_millis(700);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TURN_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_MESSAGE_CHARS: usize = 8_000;
const MAX_DISPLAY_BYTES: usize = 512 * 1024;
const MAX_DISPLAY_MESSAGES: usize = 80;
const INPUT_HEIGHT: f32 = 48.;
const COMPOSER_PAD: i8 = 12;
const COMPOSER_STROKE: f32 = 1.;
const MAX_CHAT_WIDTH: f32 = 760.;
const MAX_CHATS: usize = 32;

#[derive(Clone, PartialEq, Eq)]
struct Deployment {
    id: String,
    label: String,
}

#[derive(Clone, PartialEq, Eq)]
struct Model {
    id: String,
    name: String,
    context_window: Option<u64>,
    efforts: Vec<String>,
    deployments: Vec<Deployment>,
}

#[derive(Clone, PartialEq, Eq)]
struct Proposal {
    token: String,
    summary: String,
    public_model: String,
    enabled: bool,
    expires: Instant,
    revision: u64,
}

impl Proposal {
    fn show(&self, ui: &mut egui::Ui, en: bool) -> Option<bool> {
        kit::surface(ui, Rung::Md, |ui| {
            egui::Frame::NONE
                .inner_margin(10.)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::splat(16.), egui::Sense::hover());
                        paint_icon(
                            ui.painter(),
                            rect,
                            &lucide::SHIELD_CHECK,
                            ui.tokens().foreground,
                            1.8,
                        );
                        ui.label(
                            RichText::new(text(en, "Confirm route change", "确认线路更改"))
                                .semibold(),
                        );
                    });
                    ui.add(egui::Label::new(&self.summary).wrap().selectable(true));
                    kit::hint(
                        ui,
                        &format!(
                            "{}: {}",
                            text(en, "Public model", "公开模型"),
                            self.public_model
                        ),
                    );
                    ui.add_space(6.);
                    ui.horizontal(|ui| {
                        let width = (ui.available_width() - ui.spacing().item_spacing.x) / 2.;
                        let cancel =
                            kit::Button::secondary(text(en, "Cancel", "取消")).answer(ui, width);
                        let action = if self.enabled {
                            kit::Button::primary(text(en, "Enable route", "启用线路"))
                        } else {
                            kit::Button::destructive(text(en, "Disable route", "停用线路"))
                        };
                        let approve = action.answer(ui, width);
                        if cancel.clicked() {
                            Some(false)
                        } else {
                            approve.clicked().then_some(true)
                        }
                    })
                    .inner
                })
                .inner
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnState {
    Running,
    // Local intent is irreversible, even if the cancellation reply is lost.
    // Retry cancel or reset the session; never poll for a proposal again.
    CancelRequested,
    Complete,
    Failed,
    Cancelled,
}

impl TurnState {
    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "running" => Some(Self::Running),
            "complete" => Some(Self::Complete),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

struct Turn {
    id: String,
    state: TurnState,
    started: Instant,
}

#[derive(Clone, Default)]
struct Activity {
    name: String,
    state: String,
    detail: Option<String>,
}

struct DisplayMessage {
    time: chrono::DateTime<chrono::Local>,
    files: Vec<files::File>,
    user: bool,
    text: String,
    task: Option<tasks::Draft>,
    rejected: bool,
}

impl DisplayMessage {
    fn show(&self, ui: &mut egui::Ui, en: bool) {
        let tokens = ui.tokens();
        let align = if self.user {
            egui::Align::RIGHT
        } else {
            egui::Align::LEFT
        };
        let name = if self.user {
            text(en, "You", "你")
        } else {
            text(en, "Assistant", "助手")
        };
        ui.add_space(16.);
        let message = ui.with_layout(egui::Layout::top_down(align), |ui| {
            ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
                node.set_role(egui::accesskit::Role::Group);
                node.set_label(name);
            });
            let body = egui::Label::new(
                RichText::new(&self.text)
                    .size(14.)
                    .color(tokens.card_foreground),
            )
            .halign(egui::Align::LEFT)
            .wrap()
            .selectable(true);
            if self.user {
                ui.set_max_width(ui.available_width() * 0.82);
                egui::Frame::NONE
                    .fill(tokens.secondary)
                    .corner_radius(kit::radius(ui.ctx(), Rung::Xl))
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        files::sent(ui, &self.files);
                        if !self.text.is_empty() {
                            ui.add(body);
                        }
                    });
            } else if !self.text.is_empty() {
                files::markdown(ui, &self.text);
                ui.horizontal(|ui| {
                    let label = text(en, "Copy reply", "复制回复");
                    if kit::tool_button(ui, &lucide::COPY, label, true).clicked() {
                        ui.ctx().copy_text(self.text.clone());
                    }
                    kit::hint(ui, &self.time.format("%H:%M").to_string());
                });
            }
        });
        message
            .response
            .on_hover_text(format!("{name}  {}", self.time.format("%Y-%m-%d %H:%M:%S")));
    }
}

struct Request {
    id: u64,
    sent: Instant,
}

impl Request {
    fn send(api: &mut Api, operation: &str, body: Value) -> Self {
        Self {
            id: api.host(&format!("/host/chat/{operation}"), body),
            sent: Instant::now(),
        }
    }
}

enum Operation {
    Start,
    Cancel,
    Reset,
    Confirm { approve: bool, summary: String },
}

struct Pending {
    request: Request,
    operation: Operation,
}

struct ChangeResult {
    applied: bool,
    summary: String,
}

#[derive(Default)]
pub(crate) struct Chatbox {
    active: bool,
    epoch: Option<u64>,
    current: Conversation,
    recent: Vec<Conversation>,
    next_id: u64,
    drawer_open: bool,
    archived_open: bool,
    delete_confirming: Option<u64>,
    tasks: tasks::Tasks,
    models_request: Option<Request>,
    models_error: Option<String>,
}

#[derive(Default)]
struct Conversation {
    local_id: u64,
    archived: bool,
    selected: String,
    // None means ordinary routing. A removed pin must never turn into Auto.
    deployment_id: Option<String>,
    effort: Option<String>,
    models: Arc<[Model]>,
    conversation: Option<String>,
    turn: Option<Turn>,
    pending: Option<Pending>,
    poll_request: Option<Request>,
    next_poll: Option<Instant>,
    messages: Vec<DisplayMessage>,
    compactions: u64,
    input: String,
    tray: files::Tray,
    input_id: Option<egui::Id>,
    editor_generation: u64,
    composing: bool,
    focus_input: bool,
    scroll_bottom: bool,
    review_task: Option<tasks::Draft>,
    proposal: Option<Proposal>,
    activities: Vec<Activity>,
    result: Option<ChangeResult>,
    error: Option<String>,
    poll_error: Option<String>,
    cancel_after_start: bool,
    reset_after_start: bool,
    reset_required: bool,
    refresh_models: bool,
}

fn text(en: bool, english: &'static str, chinese: &'static str) -> &'static str {
    if en { english } else { chinese }
}

enum RouteChoice {
    Value(usize),
    Deployment(Option<String>),
}

fn route_menu(
    ui: &mut egui::Ui,
    response: &egui::Response,
    label: &str,
    options: &[&str],
    current: usize,
    route: Option<(&Model, Option<&str>, bool)>,
) -> Option<RouteChoice> {
    let mut chosen = None;
    let screen = ui.ctx().content_rect();
    let above = response.rect.top() - screen.top();
    let below = screen.bottom() - response.rect.bottom();
    let opens_up = above >= 344. || above >= below;
    let height = (if opens_up { above } else { below } - 24.).clamp(48., 320.);
    let align = if opens_up {
        egui::RectAlign::TOP_END
    } else {
        egui::RectAlign::BOTTOM_END
    };
    let width = (screen.width() - 32.).clamp(80., 280.);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::ComboBox);
        node.set_label(label);
        if let Some(value) = options.get(current) {
            node.set_value(*value);
        }
    });
    let target = if crate::mobile::active(ui.ctx()) {
        crate::mobile::TARGET
    } else {
        26.
    };
    let mode = response.id.with("deployments");
    if response.clicked() {
        ui.data_mut(|data| data.remove::<bool>(mode));
    }
    egui::Popup::menu(response)
        .align(align)
        .align_alternatives(&[])
        .gap(6.)
        .width(width)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(width);
            let children =
                route.is_some() && ui.data(|data| data.get_temp::<bool>(mode).unwrap_or_default());
            let mut rows = egui::ScrollArea::vertical()
                .id_salt(children)
                .max_height(height);
            if route.is_some() {
                rows = rows
                    .max_height((height - target.max(30.) - 12.).max(target))
                    .auto_shrink([false, false]);
            }
            rows.show(ui, |ui| {
                let mut item = |name: &str, active: bool| {
                    let row = ui.add(
                        egui::Button::selectable(active, name)
                            .truncate()
                            .min_size(Vec2::new(ui.available_width(), target)),
                    );
                    kit::tooltip(ui, &row, name);
                    if row.clicked() {
                        ui.close();
                    }
                    row.clicked()
                };
                if let Some((model, pin, en)) = route.filter(|_| children) {
                    if item(
                        text(en, "Auto (normal routing)", "自动（正常路由）"),
                        pin.is_none(),
                    ) {
                        chosen = Some(RouteChoice::Deployment(None));
                    }
                    for child in &model.deployments {
                        if item(&child.label, Some(child.id.as_str()) == pin) {
                            chosen = Some(RouteChoice::Deployment(Some(child.id.clone())));
                        }
                    }
                } else {
                    for (i, option) in options.iter().enumerate() {
                        if item(option, i == current) {
                            chosen = Some(RouteChoice::Value(i));
                        }
                    }
                }
            });
            if let Some((model, pin, en)) = route {
                kit::divider(ui);
                let value = match pin {
                    None => text(en, "Auto", "自动"),
                    Some(id) => model
                        .deployments
                        .iter()
                        .find(|child| child.id == id)
                        .map_or(text(en, "Unavailable", "不可用"), |child| {
                            child.label.as_str()
                        }),
                };
                let (name, icon) = if children {
                    (model.id.clone(), &lucide::CHEVRON_LEFT)
                } else {
                    (
                        format!("{}  {value}", text(en, "Deployment", "子模型")),
                        &lucide::CHEVRON_RIGHT,
                    )
                };
                let footer = kit::navigation_item(
                    ui,
                    Vec2::new(ui.available_width(), target.max(30.)),
                    icon,
                    &name,
                    false,
                    kit::NavLabel::Full,
                );
                if footer.clicked() {
                    ui.data_mut(|data| data.insert_temp(mode, !children));
                    ui.ctx().request_discard("deployment list");
                }
            }
        });
    if chosen.is_some() {
        ui.ctx().request_discard("assistant route selected");
    }
    chosen
}

fn effort_label(en: bool, effort: &str) -> &str {
    match effort {
        "none" => text(en, "Off", "关闭"),
        "minimal" => text(en, "Minimal", "极低"),
        "low" => text(en, "Low", "低"),
        "medium" => text(en, "Medium", "中"),
        "high" => text(en, "High", "高"),
        "xhigh" => text(en, "Extra high", "极高"),
        "max" => text(en, "Max", "最大"),
        "ultra" => text(en, "Ultra", "超高"),
        other => other,
    }
}

fn required_string(value: &Value, key: &str, max: usize) -> Result<String, ()> {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= max)
        .map(str::to_owned)
        .ok_or(())
}

fn successful(reply: Result<Value, String>) -> Result<Value, String> {
    let value = reply?;
    if value["ok"] == true {
        Ok(value)
    } else {
        Err(value["error"]["message"]
            .as_str()
            .unwrap_or("The assistant returned an invalid response.")
            .to_owned())
    }
}

fn parse_models(value: &Value) -> Result<Vec<Model>, ()> {
    let rows = value["models"].as_array().ok_or(())?;
    let mut models = Vec::with_capacity(rows.len());
    let mut seen = HashSet::new();
    for row in rows {
        let id = required_string(row, "id", 1024)?;
        if !seen.insert(id.clone()) {
            return Err(());
        }
        let mut deployments = Vec::new();
        let mut children = HashSet::new();
        for child in row["deployments"].as_array().ok_or(())? {
            let id = required_string(child, "id", 256)?;
            let name = required_string(child, "name", 2048)?;
            if !children.insert(id.clone()) {
                return Err(());
            }
            let mut label = name.clone();
            let mut ordinal = 1;
            while deployments.iter().any(|d: &Deployment| d.label == label) {
                ordinal += 1;
                label = format!("{name} ({ordinal})");
            }
            deployments.push(Deployment { id, label });
        }
        models.push(Model {
            name: required_string(row, "name", 2048)?,
            id,
            context_window: row["context_window"].as_u64(),
            efforts: row["supported_efforts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            deployments,
        });
    }
    Ok(models)
}

fn parse_proposal(value: &Value, received: Instant) -> Result<Option<Proposal>, ()> {
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(Proposal {
        token: required_string(value, "token", 1024)?,
        summary: required_string(value, "summary", 4096)?,
        public_model: required_string(value, "public_model", 1024)?,
        enabled: value["enabled"].as_bool().ok_or(())?,
        expires: received
            .checked_add(Duration::from_millis(
                value["remaining_ms"].as_u64().ok_or(())?,
            ))
            .ok_or(())?,
        revision: value["revision"].as_u64().ok_or(())?,
    }))
}

impl Chatbox {
    fn authorized(api: &Api) -> bool {
        // Api.busy is only the login/logout handshake. Never write it, and do
        // not use snapshot refresh/loading or unrelated writes to gate chat.
        !api.login && !api.busy && !api.snapshot.is_null()
    }

    fn clear_session(&mut self, api: &mut Api) {
        self.tasks.clear_session(api);
        if let Some(request) = self.models_request.take() {
            api.discard_read(request.id);
        }
        for chat in self
            .recent
            .iter_mut()
            .chain(std::iter::once(&mut self.current))
        {
            chat.discard_requests(api);
            chat.clear_editor(api.context());
        }
        let local_id = self.next_id.wrapping_add(1);
        *self = Self {
            next_id: local_id,
            current: Conversation {
                local_id,
                ..Default::default()
            },
            ..Self::default()
        };
    }

    pub(crate) fn has_proposal(&self) -> bool {
        self.current.proposal.is_some() || self.recent.iter().any(|chat| chat.proposal.is_some())
    }

    fn new_chat(&mut self, ctx: &egui::Context) {
        self.drawer_open = false;
        self.delete_confirming = None;
        if !self.current.empty() && self.recent.len() + 1 < MAX_CHATS {
            self.next_id = self.next_id.wrapping_add(1);
            let next = Conversation {
                local_id: self.next_id,
                models: self.current.models.clone(),
                selected: self.current.selected.clone(),
                deployment_id: self.current.deployment_id.clone(),
                effort: self.current.effort.clone(),
                ..Default::default()
            };
            self.current.blur(ctx);
            self.recent
                .insert(0, std::mem::replace(&mut self.current, next));
        }
        self.current.focus_input = true;
    }

    fn switch_chat(&mut self, ctx: &egui::Context, index: usize) {
        let next = self.recent.remove(index);
        self.current.blur(ctx);
        let mut old = std::mem::replace(&mut self.current, next);
        if old.empty() {
            old.clear_editor(ctx);
        } else {
            self.recent.insert(0, old);
        }
        self.drawer_open = false;
        self.current.focus_input = true;
    }
}

fn forget_editor(ctx: &egui::Context, id: egui::Id) {
    ctx.memory_mut(|memory| memory.surrender_focus(id));
    ctx.data_mut(|data| {
        data.remove::<egui::text_edit::TextEditState>(id);
        data.remove::<Option<Result<String, String>>>(id.with("paste-result"));
        data.remove::<egui::text::CCursorRange>(id.with("context-selection"));
    });
}

impl Conversation {
    fn empty(&self) -> bool {
        self.input.is_empty()
            && self.tray.empty()
            && self.messages.is_empty()
            && self.conversation.is_none()
            && self.pending.is_none()
            && !self.reset_required
    }

    fn blur(&mut self, ctx: &egui::Context) {
        if let Some(id) = self.input_id {
            ctx.memory_mut(|memory| memory.surrender_focus(id));
        }
        self.composing = false;
    }

    fn clear_editor(&mut self, ctx: &egui::Context) {
        if let Some(id) = self.input_id.take() {
            forget_editor(ctx, id);
        }
        self.editor_generation = self.editor_generation.wrapping_add(1);
        self.composing = false;
    }

    fn discard_requests(&mut self, api: &mut Api) {
        if let Some(request) = self.poll_request.take() {
            api.discard_read(request.id);
        }
        if let Some(pending) = self.pending.take() {
            // Dropping a host reply does not cancel the server operation.
            api.discard_read(pending.request.id);
        }
    }
}

impl Chatbox {
    fn refresh_models(&mut self, api: &mut Api) {
        if Self::authorized(api) && self.models_request.is_none() {
            self.models_request = Some(Request::send(api, "models", json!({})));
            self.models_error = None;
        }
    }
}

impl Conversation {
    fn running(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|turn| turn.state == TurnState::Running)
    }

    fn can_cancel(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| {
            matches!(turn.state, TurnState::Running | TurnState::CancelRequested)
        })
    }

    fn start_pending(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| matches!(p.operation, Operation::Start))
    }

    fn selected_model(&self) -> Option<&Model> {
        self.models.iter().find(|model| model.id == self.selected)
    }

    fn select_model(&mut self, model: String) {
        if self.selected != model {
            self.selected = model;
            self.deployment_id = None;
            self.reconcile_effort();
        }
    }

    fn reconcile_effort(&mut self) {
        if self.effort.as_ref().is_some_and(|effort| {
            !self
                .selected_model()
                .is_some_and(|model| model.efforts.contains(effort))
        }) {
            self.effort = None;
        }
    }

    fn selected_available(&self) -> bool {
        self.selected_model().is_some_and(|model| {
            self.deployment_id.as_ref().is_none_or(|pin| {
                model
                    .deployments
                    .iter()
                    .any(|deployment| &deployment.id == pin)
            })
        })
    }

    fn can_send(&self) -> bool {
        self.pending.is_none()
            && !self.can_cancel()
            && !self.reset_required
            && self.proposal.is_none()
            && self.selected_available()
            && self.tray.ready()
            && (!self.input.trim().is_empty() || !self.tray.files.is_empty())
            && self.input.chars().count() <= MAX_MESSAGE_CHARS
            && self.messages.len() < MAX_DISPLAY_MESSAGES - 1
            && self.display_bytes() + self.input.len() <= MAX_DISPLAY_BYTES
    }

    fn display_bytes(&self) -> usize {
        self.messages
            .iter()
            .map(|m| m.text.len() + m.task.as_ref().map_or(0, tasks::Draft::bytes))
            .sum()
    }

    fn start_body(&self, message: &str) -> Value {
        let mut body = json!({"model":self.selected,"message":message});
        if !self.tray.files.is_empty() {
            body["attachments"] =
                Value::Array(self.tray.files.iter().map(files::File::body).collect());
        }
        if let Some(pin) = &self.deployment_id {
            body["deployment_id"] = pin.as_str().into();
        }
        if let Some(effort) = &self.effort {
            body["reasoning_effort"] = effort.as_str().into();
        }
        if let Some(conversation) = &self.conversation {
            body["conversation_id"] = conversation.as_str().into();
        }
        body
    }

    fn send(&mut self, api: &mut Api) {
        if !Chatbox::authorized(api) || !self.can_send() {
            return;
        }
        let message = std::mem::take(&mut self.input);
        let body = self.start_body(&message);
        self.messages.push(DisplayMessage {
            time: chrono::Local::now(),
            user: true,
            files: std::mem::take(&mut self.tray.files),
            text: message,
            task: None,
            rejected: false,
        });
        self.turn = None;
        self.activities.clear();
        self.result = None;
        self.error = None;
        self.poll_error = None;
        self.clear_editor(api.context());
        self.focus_input = true;
        self.scroll_bottom = true;
        self.pending = Some(Pending {
            request: Request::send(api, "start", body),
            operation: Operation::Start,
        });
    }

    fn turn_body(&self) -> Option<Value> {
        Some(json!({
            "conversation_id":self.conversation.as_ref()?,
            "turn_id":self.turn.as_ref()?.id,
        }))
    }

    fn cancel(&mut self, api: &mut Api) {
        if !Chatbox::authorized(api) {
            return;
        }
        if self.start_pending() {
            self.cancel_after_start = true;
            return;
        }
        if self.pending.is_some() || !self.can_cancel() {
            return;
        }
        if let Some(request) = self.poll_request.take() {
            api.discard_read(request.id);
        }
        if let Some(body) = self.turn_body() {
            self.turn.as_mut().expect("owned turn").state = TurnState::CancelRequested;
            self.proposal = None;
            self.next_poll = None;
            self.poll_error = None;
            self.error = None;
            self.scroll_bottom = true;
            self.pending = Some(Pending {
                request: Request::send(api, "cancel", body),
                operation: Operation::Cancel,
            });
        }
    }

    fn reset(&mut self, api: &mut Api) {
        if !Chatbox::authorized(api)
            || self.pending.as_ref().is_some_and(|p| {
                matches!(p.operation, Operation::Reset | Operation::Confirm { .. })
            })
        {
            return;
        }
        self.archived = false;
        self.messages.clear();
        self.compactions = 0;
        self.tray = Default::default();
        self.review_task = None;
        self.input.clear();
        self.clear_editor(api.context());
        self.proposal = None;
        self.result = None;
        self.activities.clear();
        self.error = None;
        self.poll_error = None;
        self.reset_required = true;
        self.scroll_bottom = true;
        // A start response owns the IDs needed to reset it. Drain that reply
        // before resetting, rather than racing reset against a late start.
        if self.pending.is_some() {
            self.reset_after_start = true;
            return;
        }
        self.send_reset(api);
    }

    fn send_reset(&mut self, api: &mut Api) {
        if let Some(request) = self.poll_request.take() {
            api.discard_read(request.id);
        }
        self.next_poll = None;
        let Some(id) = &self.conversation else {
            self.reset_required = false;
            self.focus_input = true;
            return;
        };
        let body = json!({"conversation_id":id});
        self.pending = Some(Pending {
            request: Request::send(api, "reset", body),
            operation: Operation::Reset,
        });
    }

    fn confirm(&mut self, api: &mut Api, approve: bool) {
        self.expire_proposal(api);
        if !Chatbox::authorized(api)
            || self.pending.is_some()
            || self.reset_required
            || !self
                .turn
                .as_ref()
                .is_some_and(|turn| turn.state == TurnState::Complete)
        {
            return;
        }
        let Some(mut body) = self.turn_body() else {
            return;
        };
        let Some(proposal) = self.proposal.take() else {
            return;
        };
        body["token"] = proposal.token.into();
        body["approve"] = approve.into();
        self.error = None;
        self.result = None;
        // The local card is single-use too: a failed/ambiguous apply must not
        // offer a second write. Only a new server proposal can authorize it.
        self.pending = Some(Pending {
            request: Request::send(api, "confirm", body),
            operation: Operation::Confirm {
                approve,
                summary: proposal.summary,
            },
        });
    }
}

impl Chatbox {
    /// Poll replies on every page. Only entering the authorized Assistant page
    /// refreshes its catalog; opening the page does not start inference.
    pub(crate) fn poll(&mut self, api: &mut Api, visible: bool) {
        let authorized = Self::authorized(api);
        if self.epoch.is_some() && (self.epoch != Some(api.epoch) || !authorized) {
            self.clear_session(api);
        }
        if !authorized {
            return;
        }
        self.epoch = Some(api.epoch);
        if self.active != visible {
            self.active = visible;
            if visible {
                self.refresh_models(api);
                self.current.focus_input = !self.drawer_open && !self.tasks.open;
            } else {
                self.current.blur(api.context());
                self.tasks.blur(api.context());
            }
        }
        self.poll_models(api);
        self.tasks.poll(api, visible);
        self.current.poll(api);
        for chat in &mut self.recent {
            chat.poll(api);
        }
        let mut refresh_models = std::mem::take(&mut self.current.refresh_models);
        for chat in &mut self.recent {
            refresh_models |= std::mem::take(&mut chat.refresh_models);
        }
        if refresh_models {
            if let Some(request) = self.models_request.take() {
                api.discard_read(request.id);
            }
            self.refresh_models(api);
        }
        self.recent.retain(|chat| !chat.empty());
        if self.models_request.is_some() {
            api.context()
                .request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl Conversation {
    fn expire_proposal(&mut self, api: &Api) {
        if self.proposal.as_ref().is_some_and(|proposal| {
            Instant::now() >= proposal.expires
                || api.snapshot["revision"]
                    .as_u64()
                    .is_some_and(|revision| revision > proposal.revision)
        }) {
            self.proposal = None;
            self.error = Some(
                text(
                    api.english(),
                    "The route confirmation expired or settings changed. Ask for a new proposal.",
                    "线路确认已过期或配置已变化，请重新请求操作建议。",
                )
                .into(),
            );
        }
        if let Some(proposal) = &self.proposal {
            api.context()
                .request_repaint_after(proposal.expires.saturating_duration_since(Instant::now()));
        }
    }

    fn poll(&mut self, api: &mut Api) {
        self.expire_proposal(api);
        if let Some(pending) = self.pending.take() {
            if let Some(reply) = api.take(pending.request.id) {
                let rejected = matches!(pending.operation, Operation::Start)
                    && reply.as_ref().is_ok_and(Self::explicit_start_rejection);
                if rejected {
                    self.restore_rejected_start(api, reply);
                } else {
                    self.finish_operation(api, pending.operation, successful(reply));
                }
            } else if pending.request.sent.elapsed() >= REQUEST_TIMEOUT {
                api.discard_read(pending.request.id);
                self.finish_operation(api, pending.operation, Err(text(api.english(),
                    "The request timed out. Its result is unknown; clear the conversation before sending again.",
                    "请求超时，结果尚未确认；请清空会话后再发送。",
                ).into()));
            } else {
                self.pending = Some(pending);
            }
        }
        if let Some(request) = self.poll_request.take() {
            if let Some(reply) = api.take(request.id) {
                match successful(reply)
                    .and_then(|value| self.accept_poll(&value, api.english(), request.sent))
                {
                    Ok(()) => self.poll_error = None,
                    Err(error) => self.poll_error = Some(error),
                }
                self.next_poll = self.running().then(|| {
                    Instant::now()
                        + if self.poll_error.is_some() {
                            Duration::from_secs(3)
                        } else {
                            POLL_INTERVAL
                        }
                });
            } else if request.sent.elapsed() >= REQUEST_TIMEOUT {
                api.discard_read(request.id);
                self.poll_error = Some(
                    text(
                        api.english(),
                        "Status request timed out. Retrying…",
                        "状态请求超时，正在重试…",
                    )
                    .into(),
                );
                self.next_poll = Some(Instant::now() + Duration::from_secs(3));
            } else {
                self.poll_request = Some(request);
            }
        }
        self.expire_proposal(api);
        if self.running() && self.pending.is_none() && !self.reset_required {
            if self
                .turn
                .as_ref()
                .is_some_and(|turn| turn.started.elapsed() >= TURN_TIMEOUT)
            {
                self.reset_required = true;
                self.error = Some(text(api.english(), "The turn exceeded the time limit. Cancelling; clear the conversation to continue.", "处理超过时间限制，正在取消；请清空会话后继续。").into());
                self.cancel(api);
            } else if self.poll_request.is_none()
                && self.next_poll.is_none_or(|at| Instant::now() >= at)
            {
                if let Some(body) = self.turn_body() {
                    self.poll_request = Some(Request::send(api, "poll", body));
                }
            }
        }
        if self.pending.is_some()
            || self.poll_request.is_some()
            || self.running() && !self.reset_required
        {
            api.context()
                .request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl Chatbox {
    fn poll_models(&mut self, api: &mut Api) {
        let Some(request) = self.models_request.take() else {
            return;
        };
        let reply = if let Some(reply) = api.take(request.id) {
            successful(reply).and_then(|value| {
                parse_models(&value).map_err(|()| {
                    text(
                        api.english(),
                        "The model list is invalid. Refresh to try again.",
                        "模型列表无效，请刷新后重试。",
                    )
                    .into()
                })
            })
        } else if request.sent.elapsed() >= REQUEST_TIMEOUT {
            api.discard_read(request.id);
            Err(text(
                api.english(),
                "Could not refresh models. Try again.",
                "无法刷新模型，请重试。",
            )
            .into())
        } else {
            self.models_request = Some(request);
            return;
        };
        match reply {
            Ok(models) => {
                let models: Arc<[Model]> = models.into();
                for chat in self
                    .recent
                    .iter_mut()
                    .chain(std::iter::once(&mut self.current))
                {
                    if chat.selected.is_empty() {
                        chat.selected = models
                            .first()
                            .map(|model| model.id.clone())
                            .unwrap_or_default();
                    }
                    // Never change a missing selection or pin to a different route.
                    chat.models = models.clone();
                    chat.reconcile_effort();
                }
                self.models_error = None;
            }
            Err(error) => self.models_error = Some(error),
        }
    }
}

impl Conversation {
    fn explicit_start_rejection(value: &Value) -> bool {
        value["ok"] == false
            && matches!(
                value["error"]["code"].as_str(),
                Some(
                    "invalid_request"
                        | "gateway_unavailable"
                        | "invalid_model"
                        | "invalid_message"
                        | "message_too_large"
                )
            )
    }

    fn restore_rejected_start(&mut self, api: &mut Api, reply: Result<Value, String>) {
        self.refresh_models = reply
            .as_ref()
            .is_ok_and(|value| value["error"]["code"] == "invalid_model");
        self.error = successful(reply).err();
        self.reset_required = false;
        if self.messages.last().is_some_and(|message| message.user) {
            if self.input.is_empty() && self.tray.empty() {
                let message = self.messages.pop().expect("pending user message");
                self.tray.files = message.files;
                self.input = message.text;
                self.clear_editor(api.context());
                self.focus_input = true;
            } else if let Some(message) = self.messages.last_mut() {
                message.rejected = true;
            }
        }
        if std::mem::take(&mut self.reset_after_start) {
            self.send_reset(api);
        }
        self.cancel_after_start = false;
    }

    fn finish_operation(
        &mut self,
        api: &mut Api,
        operation: Operation,
        reply: Result<Value, String>,
    ) {
        let en = api.english();
        match operation {
            Operation::Start => {
                let parsed = reply.and_then(|value| {
                    let conversation = required_string(&value, "conversation_id", 1024);
                    let turn = required_string(&value, "turn_id", 1024);
                    match (conversation, turn, value["state"].as_str()) {
                        (Ok(conversation), Ok(turn), Some("running"))
                            if self
                                .conversation
                                .as_ref()
                                .is_none_or(|id| *id == conversation) =>
                        {
                            Ok((conversation, turn))
                        }
                        _ => Err(text(
                            en,
                            "Invalid turn response. Clear the conversation before trying again.",
                            "会话响应无效，请清空会话后重试。",
                        )
                        .into()),
                    }
                });
                match parsed {
                    Ok((conversation, id)) => {
                        self.conversation = Some(conversation);
                        self.turn = Some(Turn {
                            id,
                            state: TurnState::Running,
                            started: Instant::now(),
                        });
                        self.next_poll = Some(Instant::now());
                    }
                    Err(error) => {
                        self.reset_required = true;
                        self.error = Some(error);
                    }
                }
                if std::mem::take(&mut self.reset_after_start) {
                    self.cancel_after_start = false;
                    self.send_reset(api);
                } else if std::mem::take(&mut self.cancel_after_start) {
                    self.cancel(api);
                }
            }
            Operation::Cancel => {
                if let Ok(value) = &reply
                    && value["state"] == "cancelled"
                {
                    if let Some(turn) = &mut self.turn {
                        turn.state = TurnState::Cancelled;
                    }
                    self.proposal = None;
                    self.activities.clear();
                    self.poll_error = None;
                    self.next_poll = None;
                } else {
                    self.error = Some(reply.err().unwrap_or_else(|| text(en, "Cancellation was not confirmed. Retry cancel or clear the conversation.", "未能确认取消，请重试取消或清空会话。").into()));
                }
                if std::mem::take(&mut self.reset_after_start) {
                    self.send_reset(api);
                }
            }
            Operation::Reset => match reply {
                Ok(_) => {
                    self.conversation = None;
                    self.turn = None;
                    self.proposal = None;
                    self.activities.clear();
                    self.result = None;
                    self.error = None;
                    self.poll_error = None;
                    self.reset_required = false;
                    self.reset_after_start = false;
                    self.cancel_after_start = false;
                    self.focus_input = true;
                }
                Err(error) => {
                    self.error = Some(error);
                    self.reset_required = true;
                }
            },
            Operation::Confirm { approve, summary } => {
                // A failed transport can still have committed. Refresh to read
                // reality, but never turn an uncertain response into success.
                if approve {
                    api.refresh();
                    self.refresh_models = true;
                }
                match reply {
                    Ok(value) if value["applied"].is_boolean() && (approve || value["applied"] == false) => {
                        self.result = Some(ChangeResult {
                            applied: value["applied"] == true,
                            summary: value["summary"].as_str().unwrap_or(&summary).to_owned(),
                        });
                    }
                    Ok(_) => self.error = Some(text(en, "The change result was not confirmed. Review the current route before asking for another proposal.", "未能确认更改结果，请核对当前线路后再请求新的操作建议。").into()),
                    Err(error) => self.error = Some(error),
                }
            }
        }
    }

    fn accept_poll(&mut self, value: &Value, en: bool, sent: Instant) -> Result<(), String> {
        let invalid = || {
            text(
                en,
                "The assistant status is invalid. Cancel or clear the conversation.",
                "助手状态无效，请取消或清空会话。",
            )
            .to_owned()
        };
        let state = TurnState::parse(&value["state"]).ok_or_else(invalid)?;
        if !self.running() {
            return Ok(());
        }
        let proposal = if state == TurnState::Complete {
            parse_proposal(&value["proposal"], sent).map_err(|()| invalid())?
        } else {
            None
        };
        let task = if state == TurnState::Complete && !value["task_draft"].is_null() {
            Some(tasks::Draft::parse(&value["task_draft"]).ok_or_else(invalid)?)
        } else {
            None
        };
        let size = self.display_bytes() + task.as_ref().map_or(0, tasks::Draft::bytes);
        let reply = if state == TurnState::Complete {
            match &value["reply"] {
                Value::String(reply)
                    if size + reply.len() <= MAX_DISPLAY_BYTES
                        && self.messages.len() < MAX_DISPLAY_MESSAGES =>
                {
                    Some(reply.clone())
                }
                Value::Null
                    if task.is_none()
                        || (size <= MAX_DISPLAY_BYTES
                            && self.messages.len() < MAX_DISPLAY_MESSAGES) =>
                {
                    None
                }
                _ => {
                    self.reset_required = true;
                    return Err(invalid());
                }
            }
        } else {
            None
        };
        self.activities = value["activities"]
            .as_array()
            .into_iter()
            .flatten()
            .take(8)
            .filter_map(|activity| {
                Some(Activity {
                    name: required_string(activity, "name", 256).ok()?,
                    state: required_string(activity, "state", 128).ok()?,
                    detail: activity["detail"]
                        .as_str()
                        .map(|detail| detail.chars().take(160).collect()),
                })
            })
            .collect();
        self.proposal = proposal;
        if let Some(n) = value["compactions"].as_u64() {
            self.compactions = n;
        }
        self.turn.as_mut().expect("owned running turn").state = state;
        if task.is_some() || reply.as_ref().is_some_and(|reply| !reply.is_empty()) {
            self.messages.push(DisplayMessage {
                time: chrono::Local::now(),
                user: false,
                files: Vec::new(),
                text: reply.unwrap_or_default(),
                task,
                rejected: false,
            });
        }
        if state == TurnState::Failed {
            self.error = Some(
                value["error"]["message"]
                    .as_str()
                    .unwrap_or(text(
                        en,
                        "The assistant could not complete this turn.",
                        "助手未能完成本次处理。",
                    ))
                    .to_owned(),
            );
        }
        Ok(())
    }
}

impl Chatbox {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        if !Self::authorized(api) || ui.available_width() <= 0. || ui.available_height() <= 0. {
            return;
        }
        let split = ui.available_width() >= 640.;
        let en = api.english();
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        let mut body = ui.available_rect_before_wrap();
        if split || self.drawer_open {
            let mut rect = body;
            if split {
                self.drawer_open = false;
                rect.set_width((body.width() * 0.245).clamp(184., 240.));
                body.min.x = rect.right();
                let inset = f32::from(kit::page_inset(body.width()).bottom);
                if rect.height() > 2. * inset {
                    ui.painter().vline(
                        rect.right(),
                        rect.shrink(inset).y_range(),
                        egui::Stroke::new(kit::hairline(ui.ctx()), ui.tokens().border),
                    );
                }
            }
            let mut side = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("threads")
                    .max_rect(rect.shrink2(Vec2::new(10., 12.))),
            );
            side.shrink_clip_rect(rect);
            self.sidebar(&mut side, api, split);
            if !split {
                return;
            }
        }
        let mut pane = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("conversation")
                .max_rect(body),
        );
        pane.shrink_clip_rect(body);
        egui::Frame::NONE
            .inner_margin(kit::page_inset(body.width()))
            .show(&mut pane, |ui| {
                let mut rect = ui.available_rect_before_wrap();
                let width = if self.tasks.open {
                    920.
                } else {
                    MAX_CHAT_WIDTH
                };
                if rect.width() > width {
                    rect = rect.shrink2(Vec2::new((rect.width() - width) / 2., 0.));
                }
                let mut content = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                let ui = &mut content;
                if self.tasks.open {
                    if self.tasks.show(ui, api, &self.current.selected) {
                        self.current.insert_suggestion(
                            ui.ctx(),
                            text(en, "Draft a scheduled task that ", "帮我写一个定时任务："),
                        );
                    }
                    if !self.tasks.open {
                        self.current.focus_input = true;
                    }
                    return;
                }
                if !split || !self.current.is_new_thread() {
                    ui.horizontal(|ui| {
                        let tool = if crate::mobile::active(ui.ctx()) {
                            kit::touch_tool
                        } else {
                            kit::tool_button
                        };
                        if !split
                            && tool(
                                ui,
                                &lucide::PANEL_LEFT,
                                text(en, "Conversations", "会话列表"),
                                true,
                            )
                            .clicked()
                        {
                            self.current.blur(ui.ctx());
                            self.drawer_open = true;
                        }
                        if !self.current.is_new_thread() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(self.current.title(en))
                                        .size(kit::TITLE_SIZE)
                                        .semibold(),
                                )
                                .truncate(),
                            );
                        }
                    });
                    ui.add_space(4.);
                }
                ui.push_id(("chat", self.current.local_id), |ui| {
                    self.current.contents(
                        ui,
                        api,
                        self.models_request.is_some(),
                        self.models_error.as_deref(),
                    );
                });
                if let Some(draft) = self.current.review_task.take() {
                    self.current.blur(ui.ctx());
                    self.tasks.review(api, draft);
                }
            });
        ui.advance_cursor_after_rect(body);
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, api: &mut Api, split: bool) {
        let en = api.english();
        if !split
            && kit::tool_button(
                ui,
                &lucide::ARROW_LEFT,
                text(en, "Back to chat", "返回对话"),
                true,
            )
            .clicked()
        {
            self.drawer_open = false;
            self.delete_confirming = None;
            self.current.focus_input = true;
        }
        let size = Vec2::new(ui.available_width(), 34.);
        let room = self.current.empty() || self.recent.len() + 1 < MAX_CHATS;
        let new = ui
            .add_enabled_ui(room, |ui| {
                kit::navigation_item(
                    ui,
                    size,
                    &lucide::SQUARE_PEN,
                    text(en, "New chat", "新建会话"),
                    self.current.empty() && !self.tasks.open,
                    kit::NavLabel::Full,
                )
            })
            .inner;
        if new.clicked() {
            self.tasks.blur(ui.ctx());
            self.tasks.open = false;
            self.new_chat(ui.ctx());
        }
        if kit::navigation_item(
            ui,
            size,
            &lucide::CALENDAR_CLOCK,
            text(en, "Scheduled tasks", "定时任务"),
            self.tasks.open,
            kit::NavLabel::Full,
        )
        .clicked()
        {
            self.drawer_open = false;
            self.delete_confirming = None;
            self.current.blur(ui.ctx());
            self.tasks.open_list(api);
        }
        ui.add_space(14.);
        let mut switch = None;
        let mut archive = None;
        let mut delete = None;
        crate::scroll::PersistentVertical::new()
            .id_salt("chat-history")
            .min_scrolled_height(0.)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                kit::selection_list_style(ui.style_mut());
                ui.set_max_width(
                    (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                );
                for archived in [false, true] {
                    let chats = std::iter::once(&self.current)
                        .chain(&self.recent)
                        .enumerate()
                        .filter(|(_, c)| c.archived == archived && !c.empty());
                    if archived {
                        let count = chats.clone().count();
                        if count == 0 {
                            break;
                        }
                        let label = format!("{}  {count}", text(en, "Archived", "已归档"));
                        let icon = if self.archived_open {
                            &lucide::CHEVRON_DOWN
                        } else {
                            &lucide::CHEVRON_RIGHT
                        };
                        ui.add_space(6.);
                        if kit::navigation_item(
                            ui,
                            Vec2::new(ui.available_width(), 30.),
                            icon,
                            &label,
                            false,
                            kit::NavLabel::Full,
                        )
                        .clicked()
                        {
                            self.archived_open = !self.archived_open;
                            self.delete_confirming = None;
                        }
                        if !self.archived_open {
                            break;
                        }
                    } else {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                kit::hint(ui, text(en, "Recent chats", "最近会话"));
                                if chats.clone().next().is_none() {
                                    ui.add_space(4.);
                                    kit::hint(ui, text(en, "No recent chats", "暂无最近会话"));
                                }
                            });
                    }
                    for (index, chat) in chats {
                        ui.push_id(chat.local_id, |ui| {
                            let title = chat.title(en);
                            let status = if chat.proposal.is_some() {
                                Some(text(en, "Pending confirmation", "待确认"))
                            } else if chat.running() || chat.pending.is_some() {
                                Some(text(en, "Working…", "处理中…"))
                            } else if chat.reset_required {
                                Some(text(en, "Clear to continue", "请清空会话"))
                            } else if !chat.input.is_empty() || !chat.tray.empty() {
                                Some(text(en, "Draft", "草稿"))
                            } else {
                                None
                            };
                            let title =
                                status.map_or_else(|| title.clone(), |s| format!("{s}  {title}"));
                            if self.delete_confirming == Some(chat.local_id) {
                                ui.add(egui::Label::new(title).truncate());
                                ui.horizontal_wrapped(|ui| {
                                    if kit::Button::secondary(text(en, "Cancel", "取消"))
                                        .show(ui)
                                        .clicked()
                                    {
                                        self.delete_confirming = None;
                                    }
                                    if kit::Button::destructive(text(
                                        en,
                                        "Confirm deletion",
                                        "确认删除",
                                    ))
                                    .enabled(chat.pending.is_none())
                                    .show(ui)
                                    .clicked()
                                    {
                                        delete = Some(index);
                                    }
                                });
                                return;
                            }
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 1.;
                                let width = (ui.available_width() - kit::TOOL_SIZE - 1.).max(0.);
                                let selected = index == 0 && !self.tasks.open;
                                let row = ui.add_sized(
                                    [width, 30.],
                                    egui::Button::selectable(selected, &title)
                                        .truncate()
                                        .corner_radius(kit::radius(ui.ctx(), Rung::Md)),
                                );
                                kit::tooltip(ui, &row, &title);
                                if row.clicked() {
                                    switch = Some(index);
                                }
                                let actions = if index == 0 {
                                    text(en, "Current conversation actions", "当前会话操作")
                                } else {
                                    text(en, "Conversation actions", "会话操作")
                                };
                                let menu = kit::tool_menu(ui, &lucide::ELLIPSIS, actions);
                                egui::Popup::menu(&menu).width(218.).show(|ui| {
                                    let (icon, name) = if archived {
                                        (
                                            &lucide::ARCHIVE_RESTORE,
                                            text(en, "Unarchive", "取消归档"),
                                        )
                                    } else {
                                        (&lucide::ARCHIVE, text(en, "Archive", "归档"))
                                    };
                                    if kit::suggestion(ui, icon, name, ui.available_width())
                                        .clicked()
                                    {
                                        archive = Some(index);
                                        ui.close();
                                    }
                                    let name = if index == 0 {
                                        text(en, "Delete current conversation", "删除当前会话")
                                    } else {
                                        text(en, "Delete conversation", "删除会话")
                                    };
                                    if ui
                                        .add_enabled_ui(chat.pending.is_none(), |ui| {
                                            kit::suggestion(
                                                ui,
                                                &lucide::TRASH_2,
                                                name,
                                                ui.available_width(),
                                            )
                                        })
                                        .inner
                                        .clicked()
                                    {
                                        self.delete_confirming = Some(chat.local_id);
                                        ui.close();
                                    }
                                });
                            });
                        });
                    }
                }
            });
        if let Some(i) = delete {
            let chat = if i == 0 {
                &mut self.current
            } else {
                &mut self.recent[i - 1]
            };
            chat.reset(api);
            self.delete_confirming = None;
        }
        if let Some(i) = archive {
            self.delete_confirming = None;
            if i == 0 {
                self.current.archived = !self.current.archived;
                if self.current.archived {
                    if let Some(next) = self.recent.iter().position(|c| !c.archived) {
                        self.switch_chat(ui.ctx(), next);
                    } else if room {
                        self.new_chat(ui.ctx());
                    } else {
                        self.archived_open = true;
                    }
                }
            } else {
                let chat = &mut self.recent[i - 1];
                chat.archived = !chat.archived;
            }
        }
        if let Some(i) = switch {
            self.tasks.blur(ui.ctx());
            self.tasks.open = false;
            self.delete_confirming = None;
            self.drawer_open = false;
            if i > 0 {
                self.switch_chat(ui.ctx(), i - 1);
            }
            self.current.focus_input = true;
        }
    }
}

impl Conversation {
    fn title(&self, en: bool) -> String {
        let s = self
            .messages
            .first()
            .map(|msg| &msg.text)
            .unwrap_or(&self.input);
        s.trim()
            .lines()
            .next()
            .or_else(|| {
                self.messages
                    .first()
                    .map_or(&self.tray.files, |m| &m.files)
                    .first()
                    .map(|f| f.name.as_str())
            })
            .unwrap_or(text(en, "New conversation", "新会话"))
            .chars()
            .take(80)
            .collect()
    }

    // Typing or adding an attachment must not move the editor to the bottom.
    fn is_new_thread(&self) -> bool {
        self.messages.is_empty()
            && self.conversation.is_none()
            && self.pending.is_none()
            && !self.reset_required
    }

    fn contents(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        refreshing: bool,
        models_error: Option<&str>,
    ) {
        let gap = ui.spacing().item_spacing.y;
        let focused = self
            .input_id
            .is_some_and(|id| ui.memory(|m| m.has_focus(id)));
        self.tray.receive(ui, focused);
        let composer_height = self.tray.height(gap)
            + INPUT_HEIGHT
            + kit::composer_height(ui.ctx())
            + gap
            + 2. * (COMPOSER_PAD as f32 + COMPOSER_STROKE);
        let body_height = ui.available_height() - composer_height - gap;
        let home = self.is_new_thread();
        if body_height < 24. {
            crate::scroll::PersistentVertical::new()
                .id_salt("chatbox-short")
                .min_scrolled_height(0.)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(
                        (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                    );
                    if home {
                        self.composer(ui, api);
                    }
                    self.transcript_content(ui, api, refreshing, models_error);
                    if !home {
                        self.composer(ui, api);
                    }
                });
        } else if home {
            // The tray grows below this anchor. Only hints and suggestions scroll.
            let height = ui.available_height();
            if height >= 250. {
                ui.add_space(((height - 290.) * 0.44).max(0.));
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(text(
                            api.english(),
                            "What can I help with?",
                            "今天想做什么？",
                        ))
                        .size(25.)
                        .semibold(),
                    );
                });
                ui.add_space(16.);
            }
            self.composer(ui, api);
            if !self.is_new_thread() {
                // Let the transcript consume the first turn scroll request.
                ui.ctx().request_discard("first assistant message");
                return;
            }
            ui.add_space(10.);
            crate::scroll::PersistentVertical::new()
                .id_salt("chatbox-suggestions")
                .min_scrolled_height(0.)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(
                        (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                    );
                    self.transcript_content(ui, api, refreshing, models_error);
                });
        } else {
            crate::scroll::PersistentVertical::new()
                .id_salt("chatbox-transcript")
                .stick_to_bottom(true)
                .max_height(body_height)
                .min_scrolled_height(body_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(
                        (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                    );
                    self.transcript_content(ui, api, refreshing, models_error)
                });
            self.composer(ui, api);
        }
    }

    fn model_picker(&mut self, ui: &mut egui::Ui, en: bool) {
        let model = self.selected_model();
        let efforts = model.map_or(&[][..], |m| m.efforts.as_slice());
        if !efforts.is_empty() && ui.available_width() >= 84. {
            let choices = std::iter::once(text(en, "Default", "默认"))
                .chain(efforts.iter().map(|v| effort_label(en, v)))
                .collect::<Vec<_>>();
            let current = efforts
                .iter()
                .position(|v| Some(v) == self.effort.as_ref())
                .map_or(0, |i| i + 1);
            let label = text(en, "Reasoning effort", "思考强度");
            let width = ui.available_width();
            let response = kit::inline_menu(ui, choices[current], (width * 0.4).min(132.), true);
            kit::tooltip(ui, &response, &format!("{label}: {}", choices[current]));
            if let Some(RouteChoice::Value(i)) =
                route_menu(ui, &response, label, &choices, current, None)
            {
                self.effort = i.checked_sub(1).map(|i| efforts[i].clone());
            }
        }
        let choices = self
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>();
        let current = choices
            .iter()
            .position(|&s| s == self.selected)
            .unwrap_or(choices.len());
        let value = if self.selected.is_empty() {
            text(en, "Choose model", "选择模型")
        } else {
            &self.selected
        };
        let label = text(en, "Public model", "公开模型");
        let response = kit::inline_menu(
            ui,
            value,
            (ui.available_width() * 0.42).clamp(150., 280.),
            !choices.is_empty(),
        );
        if let Some(model) = self.selected_model() {
            let mut detail = format!("{}\n{}", model.name, model.id);
            if let Some(window) = model.context_window {
                detail.push_str(&format!(
                    "\n{}: {window}",
                    text(en, "Context window", "上下文窗口")
                ));
            }
            kit::tooltip(ui, &response, &detail);
        } else {
            kit::tooltip(ui, &response, value);
        }
        let route = self
            .selected_model()
            .map(|model| (model, self.deployment_id.as_deref(), en));
        match route_menu(ui, &response, label, &choices, current, route) {
            Some(RouteChoice::Value(i)) => self.select_model(self.models[i].id.clone()),
            Some(RouteChoice::Deployment(pin)) => self.deployment_id = pin,
            None => (),
        }
    }

    fn starters(&mut self, ui: &mut egui::Ui, en: bool) {
        let questions = [
            (
                &lucide::ACTIVITY,
                text(en, "Is the gateway running?", "网关正在运行吗？"),
            ),
            (
                &lucide::DATABASE,
                text(
                    en,
                    "Which chat models are available?",
                    "有哪些可用的对话模型？",
                ),
            ),
            (
                &lucide::ROUTE,
                text(en, "Which routes are disabled?", "哪些线路已停用？"),
            ),
            (
                &lucide::CALENDAR_CLOCK,
                text(
                    en,
                    "Draft an hourly gateway check",
                    "帮我写一个每小时检查网关的任务",
                ),
            ),
        ];
        // Align to the composer controls while preserving readable labels on phones.
        let cols = if ui.available_width() >= 536. { 2 } else { 1 };
        let width =
            (ui.available_width() - ui.spacing().item_spacing.x * (cols - 1) as f32) / cols as f32;
        for row in questions.chunks(cols) {
            ui.horizontal(|ui| {
                for &(icon, question) in row {
                    if kit::suggestion(ui, icon, question, width).clicked() {
                        ui.input_mut(|input| {
                            input.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
                        });
                        self.insert_suggestion(ui.ctx(), question);
                    }
                }
            });
        }
    }

    fn insert_suggestion(&mut self, ctx: &egui::Context, question: &str) {
        if !self.input.is_empty() && !self.input.ends_with('\n') {
            self.input.push('\n');
        }
        self.input.push_str(question);
        self.focus_input = true;
        if let Some(id) = self.input_id {
            ctx.memory_mut(|memory| memory.request_focus(id));
            let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(
                    egui::text::CCursor::new(self.input.chars().count()),
                )));
            state.store(ctx, id);
        }
    }

    fn transcript_content(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        refreshing: bool,
        models_error: Option<&str>,
    ) {
        let en = api.english();
        let scroll_bottom = std::mem::take(&mut self.scroll_bottom);
        // Keep even a long catalog error inside the scroll viewport. It must
        // never displace the composer or cover the route controls.
        if let Some(error) = models_error {
            kit::error_text(ui, error);
        }
        if !self.selected_available() {
            let reason = if self.selected_model().is_some() {
                text(
                    en,
                    "Pinned deployment unavailable. Select Auto or another deployment.",
                    "固定的部署不可用，请改选自动或其他部署。",
                )
            } else if refreshing {
                text(en, "Refreshing models…", "正在刷新模型…")
            } else if !self.selected.is_empty() {
                text(
                    en,
                    "Model unavailable. Select another model.",
                    "所选模型不可用，请改选其他模型。",
                )
            } else {
                text(
                    en,
                    "No chat models available. Configure a route first.",
                    "没有可用对话模型，请先配置线路。",
                )
            };
            kit::hint(ui, reason);
        }
        if self.compactions > 0 {
            kit::hint(
                ui,
                &format!(
                    "{} · {}",
                    text(en, "Context condensed", "早期上下文已压缩"),
                    self.compactions
                ),
            );
        }
        let mut restore_message = None;
        for (i, message) in self.messages.iter().enumerate() {
            ui.push_id(i, |ui| message.show(ui, en));
            if message.rejected {
                kit::hint(ui, text(en, "Message not sent", "消息未发送"));
                let edit = kit::Button::secondary(text(en, "Restore message", "恢复消息"))
                    .enabled(self.input.is_empty() && self.tray.empty() && self.pending.is_none())
                    .show(ui);
                if !self.input.is_empty() {
                    kit::tooltip(
                        ui,
                        &edit,
                        text(
                            en,
                            "Send or clear the current draft first",
                            "请先发送或清空当前草稿",
                        ),
                    );
                }
                if edit.clicked() {
                    restore_message = Some(i);
                }
            }
            if let Some(draft) = &message.task {
                if ui.push_id(i, |ui| draft.show(ui, en)).inner {
                    self.review_task = Some(draft.clone());
                }
            }
        }
        if let Some(index) = restore_message {
            let message = self.messages.remove(index);
            self.tray.files = message.files;
            self.input = message.text;
            self.clear_editor(ui.ctx());
            self.focus_input = true;
        }
        if self.pending.is_some() || self.running() {
            ui.add_space(8.);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.), egui::Sense::hover());
                crate::spinner::paint(ui, rect.center(), 14., ui.tokens().muted_foreground);
                let label = match self.pending.as_ref().map(|pending| &pending.operation) {
                    Some(Operation::Reset) => text(en, "Clearing conversation…", "正在清空会话…"),
                    Some(Operation::Cancel) => text(en, "Cancelling…", "正在取消…"),
                    Some(Operation::Confirm { approve: true, .. }) => {
                        text(en, "Applying confirmed change…", "正在应用已确认的更改…")
                    }
                    Some(Operation::Confirm { approve: false, .. }) => {
                        text(en, "Dismissing proposal…", "正在取消操作建议…")
                    }
                    _ if self.reset_after_start => {
                        text(en, "Clearing conversation…", "正在清空会话…")
                    }
                    _ if self.cancel_after_start => text(en, "Cancelling…", "正在取消…"),
                    _ => text(en, "Working…", "正在处理…"),
                };
                kit::hint(ui, label);
            });
            for activity in &self.activities {
                let (done, doing) = match activity.name.as_str() {
                    "get_app_status" => (
                        text(en, "Checked gateway status", "已查看网关状态"),
                        text(en, "Checking gateway status", "正在查看网关状态"),
                    ),
                    "list_chat_models" => (
                        text(en, "Checked available models", "已查看可用模型"),
                        text(en, "Checking available models", "正在查看可用模型"),
                    ),
                    "list_upstream_providers" => (
                        text(en, "Checked configured providers", "已查看配置的供应商"),
                        text(en, "Checking configured providers", "正在查看配置的供应商"),
                    ),
                    "fetch_upstream_models" => (
                        text(en, "Queried upstream catalog", "已查询上游模型目录"),
                        text(en, "Querying upstream catalog", "正在查询上游模型目录"),
                    ),
                    "list_routes" => (
                        text(en, "Checked routes", "已查看线路"),
                        text(en, "Checking routes", "正在查看线路"),
                    ),
                    "read_logs" => (
                        text(en, "Read recent logs", "已查看日志"),
                        text(en, "Reading recent logs", "正在查看日志"),
                    ),
                    "list_scheduled_tasks" => (
                        text(en, "Checked scheduled tasks", "已查看定时任务"),
                        text(en, "Checking scheduled tasks", "正在查看定时任务"),
                    ),
                    "draft_scheduled_task" => (
                        text(en, "Drafted a scheduled task", "已起草定时任务"),
                        text(en, "Drafting a scheduled task", "正在起草定时任务"),
                    ),
                    "propose_route_toggle" => (
                        text(en, "Prepared a route change", "已拟定线路更改"),
                        text(en, "Preparing a route change", "正在拟定线路更改"),
                    ),
                    _ => continue,
                };
                let label = if activity.state == "running" {
                    doing
                } else {
                    done
                };
                let line = match activity
                    .detail
                    .as_deref()
                    .filter(|detail| !detail.is_empty())
                {
                    Some(detail) => format!("{label} · {detail}"),
                    None => label.to_owned(),
                };
                kit::hint(ui, &line);
            }
        } else if self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.state == TurnState::Cancelled)
        {
            kit::hint(ui, text(en, "Cancelled", "已取消"));
        }
        if let Some(error) = &self.poll_error {
            kit::error_text(ui, error);
        }
        if let Some(error) = &self.error {
            kit::error_text(ui, error);
        }
        if let Some(result) = &self.result {
            ui.add_space(8.);
            ui.horizontal(|ui| {
                let (icon, label) = if result.applied {
                    (
                        &lucide::CIRCLE_CHECK,
                        text(en, "Change applied", "更改已应用"),
                    )
                } else {
                    (
                        &lucide::CIRCLE_MINUS,
                        text(en, "No change applied", "未应用更改"),
                    )
                };
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(16.), egui::Sense::hover());
                paint_icon(ui.painter(), rect, icon, ui.tokens().foreground, 1.8);
                ui.label(RichText::new(label).semibold());
            });
            ui.add(egui::Label::new(&result.summary).wrap().selectable(true));
        }
        if let Some(proposal) = &self.proposal {
            ui.add_space(8.);
            if let Some(approve) = proposal.show(ui, en) {
                self.confirm(api, approve);
            }
        }
        if self.reset_required {
            if kit::Button::secondary(text(en, "Clear conversation", "清空会话"))
                .enabled(self.pending.is_none())
                .show(ui)
                .clicked()
            {
                self.reset(api);
            }
        } else if self.input.chars().count() > MAX_MESSAGE_CHARS {
            kit::error_text(ui, text(en, "Over 8,000 characters", "消息超过 8,000 字符"));
        } else if self.messages.len() >= MAX_DISPLAY_MESSAGES - 1
            || self.display_bytes() + self.input.len() > MAX_DISPLAY_BYTES
        {
            kit::hint(
                ui,
                text(
                    en,
                    "Conversation full. Start a new chat.",
                    "会话已满，请新建会话。",
                ),
            );
        }
        if self.is_new_thread()
            && self.selected_available()
            && models_error.is_none()
            && self.input.chars().count() <= MAX_MESSAGE_CHARS
        {
            self.starters(ui, en);
        }
        if scroll_bottom {
            ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
        }
    }

    fn composer(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        let tokens = ui.tokens();
        let frame = egui::Frame::NONE
            .fill(tokens.background)
            .stroke(egui::Stroke::new(COMPOSER_STROKE, tokens.input))
            .corner_radius(kit::radius(ui.ctx(), Rung::Xl2))
            .shadow(egui::Shadow {
                offset: [0, 2],
                blur: 12,
                spread: 0,
                color: tokens.foreground.gamma_multiply(0.06),
            })
            .inner_margin(COMPOSER_PAD);
        let mut well = frame.begin(ui);
        let fields = well.content_ui.scope_builder(
            egui::UiBuilder::new().sense(egui::Sense::click()),
            |ui| {
                self.tray.show(ui, en);
                let surrender = ui
                    .ctx()
                    .options(|options| options.input_options.surrender_focus_on);
                ui.ctx().options_mut(|options| {
                    options.input_options.surrender_focus_on = egui::SurrenderFocusOn::Never;
                });
                let (focused, hovered) = self.editor(ui, api);
                ui.ctx().options_mut(|options| {
                    options.input_options.surrender_focus_on = surrender;
                });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.;
                    self.tray.pick(ui, en);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cancelling = self.can_cancel() || self.start_pending();
                        let (label, icon, enabled) = if cancelling {
                            (
                                text(en, "Cancel", "取消"),
                                &lucide::SQUARE,
                                self.pending.is_none()
                                    || self.start_pending()
                                        && !self.cancel_after_start
                                        && !self.reset_after_start,
                            )
                        } else {
                            (text(en, "Send", "发送"), &lucide::ARROW_UP, self.can_send())
                        };
                        let action = kit::composer_action(ui, icon, label, enabled);
                        kit::tooltip(
                            ui,
                            &action,
                            if cancelling {
                                label
                            } else {
                                text(
                                    en,
                                    "Enter to send, Shift+Enter for a new line",
                                    "Enter 发送，Shift+Enter 换行",
                                )
                            },
                        );
                        if action.clicked() {
                            if cancelling {
                                self.cancel(api)
                            } else {
                                self.send(api)
                            }
                        }
                        self.model_picker(ui, en);
                    });
                });
                (focused, hovered)
            },
        );
        let (mut focused, editor_hovered) = fields.inner;
        let outer_rect = well.frame.widget_rect(fields.response.rect);
        let blank = well
            .content_ui
            .interact(outer_rect, fields.response.id, egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::Text);
        let blank_clicked = blank.clicked_by(egui::PointerButton::Primary);
        if (blank.is_pointer_button_down_on() || blank_clicked)
            && let Some(id) = self.input_id
        {
            ui.ctx().request_repaint();
            ui.ctx().memory_mut(|memory| memory.request_focus(id));
            focused = true;
        } else if ui.input(|input| input.pointer.any_click())
            && !editor_hovered
            && let Some(id) = self.input_id
        {
            ui.ctx().memory_mut(|memory| memory.surrender_focus(id));
            focused = false;
        }
        if focused {
            well.frame.stroke.color = tokens.ring;
        }
        well.end(ui);
    }

    fn editor(&mut self, ui: &mut egui::Ui, api: &mut Api) -> (bool, bool) {
        let en = api.english();
        // Bound only the editor's viewport, not the text: pasting a long draft
        // must not push Send/Cancel off the canvas or silently truncate it.
        crate::scroll::PersistentVertical::new()
            .id_salt(("chatbox-composer-scroll", self.editor_generation))
            .max_height(INPUT_HEIGHT)
            .min_scrolled_height(INPUT_HEIGHT)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let focused = self
                    .input_id
                    .is_some_and(|id| ui.memory(|memory| memory.has_focus(id)));
                let popup = egui::Popup::is_any_open(ui.ctx());
                let enter = ui.input(|input| self.capture_enter(&input.events, focused, popup));
                if enter {
                    ui.input_mut(|input| {
                        input.events.retain(|event| !plain_enter(event));
                    });
                }
                let width = (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.);
                let mut response = ui.add(
                    egui::TextEdit::multiline(&mut self.input)
                        .id(egui::Id::new((
                            "chatbox-input",
                            self.local_id,
                            self.editor_generation,
                        )))
                        .frame(egui::Frame::NONE)
                        .font(egui::FontId::proportional(14.))
                        .desired_width(width)
                        .desired_rows(1)
                        .min_size(Vec2::new(width, INPUT_HEIGHT))
                        .hint_text(text(
                            en,
                            "Ask about the gateway, models or routes…",
                            "询问网关、模型或线路…",
                        )),
                );
                self.input_id = Some(response.id);
                response.ctx.accesskit_node_builder(response.id, |node| {
                    node.set_label(text(en, "Message to assistant", "发送给助手的消息"));
                });
                crate::form::edit_menu(ui, &mut response, &mut self.input, false, true);
                if self.focus_input && response.enabled() {
                    response.request_focus();
                    self.focus_input = false;
                }
                if enter && self.can_send() {
                    self.send(api);
                }
                (response.has_focus(), response.hovered())
            })
            .inner
    }

    fn capture_enter(&mut self, events: &[egui::Event], focused: bool, popup: bool) -> bool {
        if !focused {
            self.composing = false;
            return false;
        }
        // A commit and Enter may share a frame in either order. Suppress that
        // entire frame, as well as all frames while composition is active.
        let ime_frame = events
            .iter()
            .any(|event| matches!(event, egui::Event::Ime(_)));
        let blocked = self.composing || ime_frame;
        for event in events {
            if let egui::Event::Ime(event) = event {
                match event {
                    egui::ImeEvent::Enabled | egui::ImeEvent::Preedit(_) => self.composing = true,
                    egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => self.composing = false,
                }
            }
        }
        !popup && !blocked && events.iter().any(plain_enter)
    }
}

fn plain_enter(event: &egui::Event) -> bool {
    matches!(event, egui::Event::Key { key: egui::Key::Enter, pressed: true, repeat: false, modifiers, .. } if modifiers.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn fixture() -> (Chatbox, Api) {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx, "http://ui-fixture.invalid".into(), None, None);
        api.snapshot = json!({"revision":1,"language":"en"}).into();
        api.loading = false;
        let chat = Chatbox {
            epoch: Some(api.epoch),
            current: Conversation {
                selected: "Exact-Model[1m]".into(),
                models: vec![Model {
                    id: "Exact-Model[1m]".into(),
                    name: "Model".into(),
                    context_window: Some(1_000_000),
                    efforts: vec!["low".into(), "high".into()],
                    deployments: vec![Deployment {
                        id: "aabb1122".into(),
                        label: "Provider / Fixture".into(),
                    }],
                }]
                .into(),
                ..Conversation::default()
            },
            ..Chatbox::default()
        };
        (chat, api)
    }

    fn start(chat: &mut Chatbox, api: &mut Api) {
        chat.current.input = "test question".into();
        chat.current.send(api);
        let id = chat.current.pending.as_ref().unwrap().request.id;
        api.insert_test_reply(id, Ok(json!({"ok":true,"conversation_id":"conversation-a","turn_id":"turn-a","state":"running"})));
        chat.poll(api, false);
    }

    fn finish(chat: &mut Chatbox, api: &mut Api, value: Value) {
        let id = chat.current.poll_request.as_ref().unwrap().id;
        api.insert_test_reply(id, Ok(value));
        chat.poll(api, false);
    }

    fn key(shift: bool, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: if shift {
                egui::Modifiers::SHIFT
            } else {
                egui::Modifiers::NONE
            },
        }
    }

    pub(super) fn chat_frame(
        chat: &mut Chatbox,
        api: &mut Api,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let canvas = egui::Rect::from_min_max(egui::pos2(168., 70.), egui::pos2(990., 700.));
        chat_at(chat, api, canvas, events)
    }

    fn chat_at(
        chat: &mut Chatbox,
        api: &mut Api,
        canvas: egui::Rect,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let ctx = api.context().clone();
        let screen = egui::Rect::from_min_max(egui::Pos2::ZERO, canvas.max);
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(canvas));
                child.set_clip_rect(canvas);
                chat.show(&mut child, api);
            },
        )
    }

    fn control_center(
        output: &egui::FullOutput,
        matches: impl Fn(&egui::accesskit::Node) -> bool,
    ) -> egui::Pos2 {
        control_rect(output, matches).center()
    }

    pub(super) fn control_rect(
        output: &egui::FullOutput,
        matches: impl Fn(&egui::accesskit::Node) -> bool,
    ) -> egui::Rect {
        let bounds = output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .map(|(_, node)| node)
            .find(|node| matches(node))
            .expect("expected a rendered control")
            .bounds()
            .unwrap();
        egui::Rect::from_min_max(
            egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
            egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
        )
    }

    pub(super) fn click_at(pos: egui::Pos2) -> Vec<egui::Event> {
        let mut events = vec![egui::Event::PointerMoved(pos)];
        events.extend([true, false].map(|pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }));
        events
    }

    fn has_stroke(shape: &egui::Shape, color: egui::Color32) -> bool {
        match shape {
            egui::Shape::Rect(rect) => {
                rect.stroke.width == COMPOSER_STROKE && rect.stroke.color == color
            }
            egui::Shape::Vec(shapes) => shapes.iter().any(|shape| has_stroke(shape, color)),
            _ => false,
        }
    }

    fn has_composer_stroke(output: &egui::FullOutput, color: egui::Color32) -> bool {
        output
            .shapes
            .iter()
            .any(|shape| has_stroke(&shape.shape, color))
    }

    #[test]
    fn assistant_is_a_peer_of_tasks_and_logs_at_every_width() {
        for en in [true, false] {
            for size in [
                Vec2::new(320., 590.),
                Vec2::new(760., 360.),
                Vec2::new(860., 360.),
                Vec2::new(960., 560.),
                Vec2::new(1280., 700.),
            ] {
                check_window_transition(en, size);
            }
        }
    }

    fn check_window_transition(en: bool, size: Vec2) {
        let (chat, mut api) = fixture();
        api.snapshot = json!({"revision":1, "language":text(en, "en", "zh-Hans"), "service":{"state":"running"},
            "drafts":{"providers_models":{"dirty":true}},"domains":{"providers_models":{"providers":[]}}}).into();
        let ctx = api.context().clone();
        ctx.enable_accesskit();
        let mut app = crate::YoungApp::with_api(api);
        app.chatbox = chat;
        let frame = |app: &mut crate::YoungApp, width, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, size.y),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| app.app(ui),
            )
        };
        let input = text(en, "Message to assistant", "发送给助手的消息");
        let assistant = text(en, "Assistant", "助手");
        let logs = text(en, "Tasks and logs", "任务与日志");
        let nav_rect = |out: &egui::FullOutput, name: &str| {
            control_rect(out, |n| {
                n.label() == Some(name) && n.role() == egui::accesskit::Role::Button
            })
        };
        let mobile = size.x < 760.;
        let out = frame(&mut app, size.x, vec![]);
        assert!(app.nav == crate::Nav::Providers);
        let entry = nav_rect(&out, assistant);
        let activity = nav_rect(&out, logs);
        if mobile {
            let more = nav_rect(&out, text(en, "More", "更多"));
            assert_eq!(entry.y_range(), activity.y_range());
            assert!(entry.left() >= activity.right() && entry.right() <= more.left());
            assert!(entry.top() >= size.y - 60. && more.right() <= size.x);
            assert!(entry.height() >= crate::mobile::TARGET);
        } else {
            assert_eq!(entry.x_range(), activity.x_range());
            assert!(entry.top() >= activity.bottom() && entry.right() <= size.x);
            assert!(entry.right() <= 200.);
        }
        frame(&mut app, size.x, click_at(entry.center()));
        assert!(app.nav == crate::Nav::Assistant && app.page == crate::Page::Assistant);
        let tabs = frame(&mut app, size.x, vec![]);
        let nodes = &tabs
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes;
        let buttons = nodes
            .iter()
            .filter(|(_, n)| n.label() == Some(assistant))
            .collect::<Vec<_>>();
        assert_eq!(buttons.len(), 1, "no second entry in the title bar");
        assert_eq!(buttons[0].1.toggled(), Some(egui::accesskit::Toggled::True));
        let sign_out = nav_rect(&tabs, text(en, "Sign out", "退出登录"));
        assert!(!entry.intersects(sign_out) && sign_out.bottom() <= size.y);
        if mobile {
            frame(&mut app, size.x, click_at(entry.center()));
        }
        let out = frame(&mut app, size.x, vec![]);
        let editor = control_rect(&out, |n| n.label() == Some(input));
        let rail = if size.x < 760. {
            0.
        } else {
            entry.right() + 10.
        };
        assert!(
            editor.left() >= rail && editor.width() > (size.x - rail).min(800.) * 0.6,
            "{editor:?}"
        );
        app.chatbox.current.input = "draft".into();
        frame(&mut app, size.x, click_at(entry.center()));
        assert!(app.nav.title(en) == assistant && app.chatbox.current.input == "draft");
        if mobile {
            let more = nav_rect(&out, text(en, "More", "更多"));
            frame(&mut app, size.x, click_at(more.center()));
            let choices = frame(&mut app, size.x, vec![]);
            let settings = nav_rect(&choices, crate::Nav::General.title(en));
            frame(&mut app, size.x, click_at(settings.center()));
            assert!(app.nav == crate::Nav::General);
            frame(&mut app, size.x, vec![]);
        }
        let providers = nav_rect(&out, crate::Nav::Providers.title(en));
        frame(&mut app, size.x, click_at(providers.center()));
        let out = frame(&mut app, size.x, vec![]);
        assert!(app.nav == crate::Nav::Providers);
        assert!(
            !out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some(input))
        );
        frame(&mut app, size.x, click_at(entry.center()));
        for width in [1280., size.x] {
            let out = frame(&mut app, width, vec![]);
            let editor = control_rect(&out, |n| n.label() == Some(input));
            assert_eq!(app.chatbox.current.input, "draft");
            assert!(editor.right() <= width && editor.bottom() <= size.y);
            if width >= 1280. {
                assert!(editor.width() > 700. && editor.left() < width / 2.);
            }
        }
        let out = frame(&mut app, size.x, vec![]);
        let sign_out = nav_rect(&out, text(en, "Sign out", "退出登录"));
        frame(&mut app, size.x, click_at(sign_out.center()));
        assert!(app.api.busy && !app.chatbox.active);
    }

    pub(super) fn click_label(chat: &mut Chatbox, api: &mut Api, label: &str) {
        let out = chat_frame(chat, api, vec![]);
        let point = control_center(&out, |n| n.label() == Some(label) && !n.is_disabled());
        chat_frame(chat, api, click_at(point));
    }

    #[test]
    fn assistant_entry_waits_for_auth_and_refreshes_once_without_inference() {
        let (_, mut api) = fixture();
        api.context().enable_accesskit();
        let mut chat = Chatbox::default();
        let snapshot = std::mem::replace(&mut api.snapshot, Arc::new(Value::Null));
        chat.poll(&mut api, true);
        assert!(!chat.active && chat.models_request.is_none());
        api.snapshot = snapshot;
        api.busy = true;
        chat.poll(&mut api, true);
        assert!(!chat.active && chat.models_request.is_none());
        api.busy = false;
        api.loading = true;
        for reply in [
            Ok(json!({"ok":true,"models":[{"id":"Example","name":"Example","deployments":[]}]})),
            Ok(json!({"ok":true,"models":[]})),
            Err("offline".to_owned()),
        ] {
            chat.poll(&mut api, true);
            let id = chat.models_request.as_ref().unwrap().id;
            assert_eq!(
                api.recorded_test_request(id),
                Some(("/host/chat/models", &json!({})))
            );
            chat.poll(&mut api, false);
            chat.poll(&mut api, true);
            assert_eq!(chat.models_request.as_ref().unwrap().id, id);
            api.insert_test_reply(id, reply);
            chat.poll(&mut api, true);
            chat.poll(&mut api, true);
            assert!(chat.active && chat.models_request.is_none());
            assert!(chat.current.pending.is_none() && chat.current.messages.is_empty());
            assert!(api.recorded_test_request(id + 1).is_none());
            chat.poll(&mut api, false);
        }
        chat.poll(&mut api, true);
        let old = chat.models_request.as_ref().unwrap().id;
        chat.current.input = "draft".into();
        api.login = true;
        chat.poll(&mut api, false);
        assert!(!chat.active && chat.current.empty() && chat.models_request.is_none());
        api.epoch += 1;
        api.login = false;
        chat.poll(&mut api, true);
        let new = chat.models_request.as_ref().unwrap().id;
        assert_ne!(new, old);
        api.insert_test_reply(new, Ok(json!({"ok":true,"models":[]})));
        chat.poll(&mut api, true);
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            !frame
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Refresh models"))
        );
        chat.poll(&mut api, false);
        chat.poll(&mut api, true);
        assert_eq!(chat.models_request.as_ref().unwrap().id, new + 1);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn tray_logs_keeps_the_hidden_turn_and_marks_the_pending_decision() {
        let (mut chat, mut api) = fixture();
        let ctx = api.context().clone();
        ctx.enable_accesskit();
        start(&mut chat, &mut api);
        let poll = chat.current.poll_request.as_ref().unwrap().id;
        let mut app = crate::YoungApp::with_api(api);
        app.chatbox = chat;
        let frame = |app: &mut crate::YoungApp| ctx.run_ui(Default::default(), |ui| app.app(ui));
        app.navigate(crate::Nav::Assistant);
        frame(&mut app);
        let models = app.chatbox.models_request.as_ref().unwrap().id;
        app.api
            .insert_test_reply(models, Ok(json!({"ok":true,"models":[]})));
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new(crate::tray::ACTION_DATA_KEY),
                "open-logs".to_owned(),
            )
        });
        app.tray_action(&ctx);
        app.api.insert_test_reply(poll, Ok(json!({"ok":true,"state":"complete","reply":"ready",
            "proposal":{"revision":1,"remaining_ms":300000,"token":"opaque","summary":"Change route","public_model":"Target","enabled":false}})));
        frame(&mut app);
        let out = frame(&mut app);
        assert!(app.page == crate::Page::Logs && !app.chatbox.active && app.chatbox.has_proposal());
        assert!(
            out.platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| {
                    n.label() == Some("Assistant")
                        && n.description() == Some("Route change pending")
                })
        );
        app.navigate(crate::Nav::Assistant);
        frame(&mut app);
        assert!(app.chatbox.active && app.chatbox.current.proposal.is_some());
        assert_ne!(app.chatbox.models_request.as_ref().unwrap().id, models);
    }

    #[test]
    fn history_keeps_background_approval_and_drafts_in_separate_editors() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        start(&mut chat, &mut api);
        chat.current.input = "first draft".into();
        chat.current.effort = Some("high".into());
        chat.current.deployment_id = Some("aabb1122".into());
        let poll = chat.current.poll_request.as_ref().unwrap().id;
        chat_frame(&mut chat, &mut api, vec![]);
        let first_input = chat.current.input_id.unwrap();
        click_label(&mut chat, &mut api, "New chat");
        chat_frame(&mut chat, &mut api, vec![]);
        assert_ne!(chat.current.input_id.unwrap(), first_input);
        assert!(chat.current.input.is_empty() && chat.recent.len() == 1);
        chat.current.input = "second draft".into();
        chat.current.effort = None;
        chat.current.deployment_id = None;
        api.insert_test_reply(poll, Ok(json!({"ok":true,"state":"complete","reply":"ready",
            "proposal":{"revision":1,"remaining_ms":300000,"token":"opaque","summary":"Change route","public_model":"Target","enabled":false}})));
        chat.poll(&mut api, false);
        assert!(
            chat.current.can_send()
                && chat.current.proposal.is_none()
                && chat.recent[0].proposal.is_some()
        );
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let entry = control_center(&out, |n| {
            n.label()
                .is_some_and(|s| s.starts_with("Pending confirmation"))
        });
        chat_frame(&mut chat, &mut api, click_at(entry));
        chat_frame(&mut chat, &mut api, vec![]);
        assert!(!chat.current.can_send());
        assert_eq!(chat.current.input_id, Some(first_input));
        assert!(chat.current.input == "first draft" && chat.recent[0].input == "second draft");
        assert!(chat.current.effort.as_deref() == Some("high") && chat.recent[0].effort.is_none());
        assert!(chat.current.deployment_id.is_some() && chat.recent[0].deployment_id.is_none());
        click_label(&mut chat, &mut api, "Current conversation actions");
        click_label(&mut chat, &mut api, "Delete current conversation");
        assert_eq!(chat.delete_confirming, Some(chat.current.local_id));
        assert!(chat.current.pending.is_none());
        click_label(&mut chat, &mut api, "Cancel");
        assert!(chat.delete_confirming.is_none() && chat.current.pending.is_none());
        assert!(chat.current.proposal.is_some() && chat.current.input == "first draft");
        click_label(&mut chat, &mut api, "Current conversation actions");
        click_label(&mut chat, &mut api, "Delete current conversation");
        click_label(&mut chat, &mut api, "Confirm deletion");
        let id = chat.current.pending.as_ref().unwrap().request.id;
        assert!(
            api.recorded_test_request(id)
                == Some((
                    "/host/chat/reset",
                    &json!({"conversation_id":"conversation-a"})
                ))
        );
        api.insert_test_reply(id, Ok(json!({"ok":true})));
        chat.poll(&mut api, false);
        assert!(
            chat.current.empty()
                && chat.recent.len() == 1
                && chat.recent[0].input == "second draft"
        );
        api.epoch += 1;
        chat.poll(&mut api, false);
        assert!(chat.current.empty() && chat.recent.is_empty());
    }

    #[test]
    fn hover_changes_only_route_background() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let positions = |f: &egui::FullOutput| {
            f.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t)
                        if matches!(t.galley.text(), "Exact-Model[1m]" | "Default") =>
                    {
                        Some(t.pos)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let expected = positions(&frame);
        assert_eq!(expected.len(), 2);
        for label in ["Public model", "Reasoning effort", "Message to assistant"] {
            let pos = control_center(&frame, |n| n.label() == Some(label));
            let hovered = chat_frame(&mut chat, &mut api, vec![egui::Event::PointerMoved(pos)]);
            assert_eq!(positions(&hovered), expected);
        }
    }
    #[test]
    fn selecting_model_presents_new_value_without_stale_menu() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        let mut models = chat.current.models.to_vec();
        let mut other = models[0].clone();
        other.id = "Different".into();
        other.efforts.clear();
        models.push(other);
        chat.current.models = models.into();
        chat.current.input = "draft".into();
        chat_frame(&mut chat, &mut api, vec![]);
        click_label(&mut chat, &mut api, "Public model");
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let row = control_center(&out, |n| n.label() == Some("Different"));
        let first = chat_frame(&mut chat, &mut api, click_at(row));
        let next = chat_frame(&mut chat, &mut api, vec![]);
        let rect = |out: &egui::FullOutput| {
            control_rect(out, |n| {
                n.label() == Some("Public model") && n.value() == Some("Different")
            })
        };
        assert_eq!(rect(&first), rect(&next));
        assert!(!egui::Popup::is_any_open(api.context()));
        assert!(chat.current.input == "draft" && chat.current.pending.is_none());
    }

    #[test]
    fn history_hover_keeps_inactive_title_in_place() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.current.input = "A conversation title wider than the history sidebar".into();
        let title = format!("Draft  {}", chat.current.input);
        chat.new_chat(api.context());
        let position = |frame: &egui::FullOutput| {
            frame
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == title && t.galley.elided => {
                        Some((t.pos, t.galley.size()))
                    }
                    _ => None,
                })
                .unwrap()
        };
        let idle = chat_frame(&mut chat, &mut api, vec![]);
        let center = control_center(&idle, |n| n.label() == Some(title.as_str()));
        for pos in [center, egui::Pos2::ZERO] {
            let frame = chat_frame(&mut chat, &mut api, vec![egui::Event::PointerMoved(pos)]);
            assert_eq!(position(&frame), position(&idle));
        }
    }

    #[test]
    fn sidebar_archives_and_restores_drafts_from_actions_menu() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.current.input = "draft".into();
        chat_frame(&mut chat, &mut api, vec![]);
        click_label(&mut chat, &mut api, "Current conversation actions");
        click_label(&mut chat, &mut api, "Archive");
        assert!(chat.current.empty() && chat.recent[0].archived && !chat.archived_open);
        click_label(&mut chat, &mut api, "Archived  1");
        click_label(&mut chat, &mut api, "Conversation actions");
        click_label(&mut chat, &mut api, "Unarchive");
        assert!(!chat.recent[0].archived);
        click_label(&mut chat, &mut api, "Draft  draft");
        assert!(chat.current.input == "draft" && chat.recent.is_empty());
    }

    #[test]
    fn files_follow_drafts_and_restore_after_rejection() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        let file = egui::DroppedFile {
            name: "note.md".into(),
            bytes: Some(Arc::from(&b"# Heading"[..])),
            ..Default::default()
        };
        chat.current.tray.files = files::read(api.context(), vec![file], 0, 0).unwrap();
        assert!(chat.current.can_send());
        chat.new_chat(api.context());
        assert!(chat.current.tray.empty());
        chat.switch_chat(api.context(), 0);
        let output = chat_frame(&mut chat, &mut api, vec![]);
        let remove = control_rect(&output, |n| n.label() == Some("Remove attachment"));
        assert!(remove.bottom() < control_rect(&output, |n| n.label() == Some("Send")).top());
        chat.current.send(&mut api);
        let id = chat.current.pending.as_ref().unwrap().request.id;
        assert_eq!(
            api.recorded_test_request(id).unwrap().1["attachments"][0]["name"],
            "note.md"
        );
        api.insert_test_reply(id, Ok(json!({"ok":false,"error":{"code":"invalid_model"}})));
        chat.poll(&mut api, false);
        assert_eq!(chat.current.tray.files.len(), 1);
        chat_frame(&mut chat, &mut api, vec![]);
        click_label(&mut chat, &mut api, "Remove attachment");
        assert!(chat.current.empty());
    }
    #[test]
    fn rendered_effort_is_optional_and_scoped_to_the_model() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        assert!(
            chat.current
                .start_body("fixture")
                .get("reasoning_effort")
                .is_none()
        );
        chat_frame(&mut chat, &mut api, vec![]);
        click_label(&mut chat, &mut api, "Reasoning effort");
        click_label(&mut chat, &mut api, "High");
        assert_eq!(
            chat.current.start_body("fixture")["reasoning_effort"],
            "high"
        );
        chat.refresh_models(&mut api);
        let id = chat.models_request.as_ref().unwrap().id;
        api.insert_test_reply(id, Ok(json!({"ok":true,"models":[{"id":"Exact-Model[1m]","name":"Exact","deployments":[],"supported_efforts":["low"]}]})));
        chat.poll(&mut api, false);
        assert!(
            chat.current
                .start_body("fixture")
                .get("reasoning_effort")
                .is_none()
        );
    }

    #[test]
    fn new_task_opens_an_empty_prompt() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open_list(&mut api);
        let id = chat.tasks.request_id().unwrap();
        api.insert_test_reply(id, Ok(json!({"ok":true,"tasks":[]})));
        chat.poll(&mut api, false);
        click_label(&mut chat, &mut api, "New task");
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            frame
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("Save and enable") && n.is_disabled())
        );
    }
    #[test]
    fn task_editor_preview_is_optional_and_save_is_explicit() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        start(&mut chat, &mut api);
        let draft = json!({"title":"Local check","interval_minutes":60,"model":"Exact-Model[1m]","prompt":"Report the model count"});
        finish(
            &mut chat,
            &mut api,
            json!({"ok":true,"state":"complete","task_draft":draft}),
        );
        chat_frame(&mut chat, &mut api, vec![]);
        click_label(&mut chat, &mut api, "Review prompt");
        assert!(chat.tasks.open && chat.tasks.request_id().is_none());
        let disabled = |out: &egui::FullOutput| {
            out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("Save and enable") && n.is_disabled())
        };
        assert!(!disabled(&chat_frame(&mut chat, &mut api, vec![])));
        click_label(&mut chat, &mut api, "Run preview");
        let id = chat.tasks.request_id().unwrap();
        assert!(
            api.recorded_test_request(id)
                == Some((
                    "/host/chat/tasks",
                    &json!({"action":"preview","draft":draft})
                ))
        );
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let script = control_center(&out, |n| {
            n.role() == egui::accesskit::Role::MultilineTextInput
        });
        chat_frame(&mut chat, &mut api, click_at(script));
        chat_frame(&mut chat, &mut api, vec![egui::Event::Text(" ".into())]);
        assert!(chat.tasks.request_id().is_none());
        api.insert_test_reply(id, Ok(json!({"ok":true,"result":"2"})));
        chat.poll(&mut api, false);
        assert!(!disabled(&chat_frame(&mut chat, &mut api, vec![])));
        click_label(&mut chat, &mut api, "Run preview");
        let preview = chat.tasks.request_id().unwrap();
        let edited = api.recorded_test_request(preview).unwrap().1["draft"].clone();
        assert!(edited != draft);
        chat.poll(&mut api, true);
        assert!(!chat.current.focus_input);
        chat.poll(&mut api, false);
        api.insert_test_reply(preview, Ok(json!({"ok":true,"result":"2"})));
        chat.poll(&mut api, false);
        assert!(chat.tasks.open && chat.tasks.request_id().is_none());
        chat.poll(&mut api, true);
        assert!(!chat.current.focus_input);
        chat_frame(&mut chat, &mut api, vec![]);
        click_label(&mut chat, &mut api, "Save and enable");
        let save = chat.tasks.request_id().unwrap();
        assert!(
            api.recorded_test_request(save)
                == Some((
                    "/host/chat/tasks",
                    &json!({"action":"save","enabled":true,"draft":edited})
                ))
        );
        api.login = true;
        chat.poll(&mut api, false);
        assert!(!chat.active && !chat.tasks.open && chat.tasks.request_id().is_none());
    }

    #[test]
    fn new_chat_composer_stays_centered_until_the_first_send() {
        for width in [375., 639., 640., 1280.] {
            let (mut chat, mut api) = fixture();
            api.context().enable_accesskit();
            let canvas = egui::Rect::from_min_size(egui::pos2(0., 80.), Vec2::new(width, 680.));
            let frame = |chat: &mut Chatbox, api: &mut Api| chat_at(chat, api, canvas, vec![]);
            let bounds = |out: &egui::FullOutput, label: &str| {
                control_rect(out, |node| node.label() == Some(label))
            };
            let fresh = frame(&mut chat, &mut api);
            let send = bounds(&fresh, "Send");
            assert!(send.center().y < canvas.bottom() - 128.);
            let first = bounds(&fresh, "Is the gateway running?");
            let second = bounds(&fresh, "Which chat models are available?");
            assert!(first.top() > send.bottom());
            if width == 1280. {
                assert_eq!(first.top(), second.top());
                assert!(second.left() >= first.right());
            } else if width == 375. || width == 640. {
                assert!(second.top() >= first.bottom());
            }
            assert!(canvas.contains_rect(second));

            chat.current.input = "Draft".into();
            let draft = frame(&mut chat, &mut api);
            assert_eq!(bounds(&draft, "Send"), send);
            start(&mut chat, &mut api);
            let running = frame(&mut chat, &mut api);
            let stop = bounds(&running, "Cancel");
            assert!(canvas.contains_rect(stop) && canvas.bottom() - stop.bottom() < 48.);
            assert!(
                !running
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, n)| { n.label() == Some("Is the gateway running?") })
            );
        }
    }

    #[test]
    fn composer_blank_space_focuses_the_editor() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.current.input = "draft".into();
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let editor = control_rect(&frame, |node| node.label() == Some("Message to assistant"));
        let send = control_rect(&frame, |node| node.label() == Some("Send"));
        let attach = control_rect(&frame, |node| node.label() == Some("Attach files"));
        let picker = control_rect(&frame, |node| node.label() == Some("Public model"));
        let control_bottom = send.bottom() + COMPOSER_STROKE;
        let right = editor.right() + crate::scroll::SCROLLER_STRIP_WIDTH;
        let bottom = control_bottom + COMPOSER_PAD as f32 + COMPOSER_STROKE;
        let points = [
            (
                "top padding",
                egui::pos2(editor.center().x, editor.top() - 6.),
            ),
            (
                "left padding",
                egui::pos2(editor.left() - 6., editor.center().y),
            ),
            ("right padding", egui::pos2(right - 5.5, editor.center().y)),
            (
                "between editor and controls",
                egui::pos2(editor.center().x, editor.bottom() + 3.),
            ),
            (
                "controls row",
                egui::pos2(picker.left() - 50., send.center().y),
            ),
            (
                "bottom padding",
                egui::pos2(editor.center().x, bottom - 5.5),
            ),
        ];
        for (name, point) in points {
            chat_frame(&mut chat, &mut api, click_at(point));
            chat_frame(&mut chat, &mut api, vec![]);
            let id = chat.current.input_id.unwrap();
            assert!(
                api.context().memory(|memory| memory.has_focus(id)),
                "{name} at {point:?}"
            );
            chat_frame(&mut chat, &mut api, click_at(egui::pos2(5., 5.)));
            chat_frame(&mut chat, &mut api, vec![]);
            assert!(
                !api.context().memory(|memory| memory.has_focus(id)),
                "{name} blur"
            );
            chat_frame(&mut chat, &mut api, vec![]);
        }

        // Real controls keep their action and hand focus to their own control.
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let before = control_rect(&frame, |node| node.label() == Some("Attach files"));
        let picker = control_rect(&frame, |node| node.label() == Some("Public model"));
        let send = control_rect(&frame, |node| node.label() == Some("Send"));
        assert_eq!(before, attach);
        chat_frame(&mut chat, &mut api, click_at(points[0].1));
        chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            api.context()
                .memory(|memory| memory.has_focus(chat.current.input_id.unwrap()))
        );
        let frame = chat_frame(&mut chat, &mut api, click_at(picker.center()));
        assert!(
            !api.context()
                .memory(|memory| memory.has_focus(chat.current.input_id.unwrap()))
        );
        let menu = frame.platform_output.accesskit_update.as_ref().unwrap();
        assert!(
            menu.nodes
                .iter()
                .map(|(_, node)| node)
                .any(|node| node.label() == Some("Exact-Model[1m]"))
        );
        chat_frame(&mut chat, &mut api, click_at(picker.center()));
        chat_frame(&mut chat, &mut api, vec![]);
        chat_frame(&mut chat, &mut api, click_at(send.center()));
        assert!(chat.current.pending.is_some() && chat.current.input.is_empty());
    }

    #[test]
    fn composer_blank_press_focuses_before_release() {
        let (mut chat, mut api) = fixture();
        chat.current.input = "hello".into();
        chat_frame(&mut chat, &mut api, vec![]);
        let id = chat.current.input_id.unwrap();
        // A press in the line below the text starts editing without losing the
        // key that arrives while the button is still down.
        let press = click_at(egui::pos2(900., 300.));
        chat_frame(
            &mut chat,
            &mut api,
            vec![press[0].clone(), press[1].clone()],
        );
        chat_frame(&mut chat, &mut api, vec![egui::Event::Text("!".into())]);
        assert_eq!(chat.current.input, "hello!");
        assert!(api.context().memory(|memory| memory.has_focus(id)));
    }

    #[test]
    fn composer_blank_click_keeps_focus_ring_steady() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.current.input = "hello".into();
        let initial = chat_frame(&mut chat, &mut api, vec![]);
        let editor = control_rect(&initial, |node| {
            node.label() == Some("Message to assistant")
        });
        let point = egui::pos2(editor.center().x, editor.top() - 6.);
        let ring = api.context().tokens().ring;
        let idle = api.context().tokens().input;
        assert!(has_composer_stroke(&initial, idle));
        assert!(!has_composer_stroke(&initial, ring));

        let events = click_at(point);
        let pressed = chat_frame(
            &mut chat,
            &mut api,
            vec![events[0].clone(), events[1].clone()],
        );
        assert!(
            api.context()
                .memory(|memory| memory.has_focus(chat.current.input_id.unwrap()))
        );
        assert!(has_composer_stroke(&pressed, ring));
        assert!(!has_composer_stroke(&pressed, idle));

        let released = chat_frame(&mut chat, &mut api, vec![events[2].clone()]);
        assert!(
            api.context()
                .memory(|memory| memory.has_focus(chat.current.input_id.unwrap()))
        );
        assert!(has_composer_stroke(&released, ring));
        assert!(!has_composer_stroke(&released, idle));

        let settled = chat_frame(&mut chat, &mut api, vec![]);
        assert!(has_composer_stroke(&settled, ring));
        assert!(!has_composer_stroke(&settled, idle));
    }

    #[test]
    fn model_popup_fits_on_both_sides_of_the_composer() {
        for (top, height, below) in [(0., 420., true), (80., 420., false), (80., 900., false)] {
            let (mut chat, mut api) = fixture();
            api.context().enable_accesskit();
            let canvas = egui::Rect::from_min_size(egui::pos2(0., top), Vec2::new(1024., height));
            // Popups use the full window, including the area above the chat pane.
            let screen = egui::Rect::from_min_max(egui::Pos2::ZERO, canvas.max);
            let frame =
                |chat: &mut Chatbox, api: &mut Api, events| chat_at(chat, api, canvas, events);
            let model =
                |out: &egui::FullOutput| control_rect(out, |n| n.label() == Some("Public model"));
            let start = frame(&mut chat, &mut api, vec![]);
            let trigger = model(&start);
            frame(&mut chat, &mut api, click_at(trigger.center()));
            let opened = frame(&mut chat, &mut api, vec![]);
            let option = control_rect(&opened, |n| n.label() == Some("Exact-Model[1m]"));
            assert!(
                screen.contains_rect(option),
                "{option:?} outside {screen:?}, trigger {trigger:?}"
            );
            assert!(
                if below {
                    option.top() >= trigger.bottom()
                } else {
                    option.bottom() <= trigger.top()
                },
                "{option:?} vs {trigger:?} when height is {height}"
            );
            frame(&mut chat, &mut api, click_at(option.center()));
            assert!(!egui::Popup::is_any_open(api.context()));
            assert!(chat.current.pending.is_none());
        }
    }

    #[test]
    fn starter_adds_to_the_draft_and_focuses_without_submitting() {
        for (language, question) in [
            ("en", "Is the gateway running?"),
            ("zh-Hans", "哪些线路已停用？"),
        ] {
            let (mut chat, mut api) = fixture();
            api.snapshot = json!({"revision":1,"language":language}).into();
            chat.current.input = "draft".into();
            api.context().enable_accesskit();
            chat_frame(&mut chat, &mut api, vec![]);
            let frame = chat_frame(&mut chat, &mut api, vec![]);
            let starter = control_center(&frame, |node| {
                node.role() == egui::accesskit::Role::Button && node.label() == Some(question)
            });
            chat_frame(&mut chat, &mut api, click_at(starter));
            assert!(
                api.context()
                    .memory(|mem| mem.has_focus(chat.current.input_id.unwrap()))
            );
            chat_frame(&mut chat, &mut api, vec![egui::Event::Text("!".into())]);
            assert!(chat.current.input == format!("draft\n{question}!"));
            assert!(
                chat.current.pending.is_none()
                    && chat.current.messages.is_empty()
                    && chat.current.can_send()
            );
        }
    }

    #[test]
    fn keyboard_suggestion_fills_short_canvas_without_starting_a_turn() {
        use egui::accesskit::{Action, ActionRequest, TreeId};

        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        let canvas = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(320., 210.));
        let frame = chat_at(&mut chat, &mut api, canvas, vec![]);
        let question = "Is the gateway running?";
        let target_node = frame
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .into_iter()
            .find(|(_, node)| node.label() == Some(question))
            .unwrap()
            .0;
        chat_at(
            &mut chat,
            &mut api,
            canvas,
            vec![egui::Event::AccessKitActionRequest(ActionRequest {
                target_node,
                action: Action::Focus,
                target_tree: TreeId::ROOT,
                data: None,
            })],
        );
        chat_at(&mut chat, &mut api, canvas, vec![key(false, false)]);
        assert_eq!(chat.current.input, question);
        assert!(chat.current.pending.is_none() && chat.current.messages.is_empty());
        assert!(
            api.context()
                .memory(|m| m.has_focus(chat.current.input_id.unwrap()))
        );
    }

    #[test]
    fn rendered_route_decisions_only_confirm_the_owned_proposal() {
        for (enabled, approve) in [(true, true), (false, true), (false, false)] {
            let (mut chat, mut api) = fixture();
            api.context().enable_accesskit();
            start(&mut chat, &mut api);
            finish(
                &mut chat,
                &mut api,
                json!({
                    "ok":true,"state":"complete","reply":"Other text",
                    "proposal":{"revision":1,"remaining_ms":300000,"token":"opaque","summary":"Target on Fixture (route B)",
                    "public_model":"Target","enabled":enabled}
                }),
            );
            chat.current.input = "next draft".into();
            chat_frame(&mut chat, &mut api, vec![]);
            let frame = chat_frame(&mut chat, &mut api, vec![]);
            let action = if enabled {
                "Enable route"
            } else {
                "Disable route"
            };
            let accept = control_center(&frame, |node| node.label() == Some(action));
            let cancel = control_center(&frame, |node| node.label() == Some("Cancel"));
            assert!(accept.x > cancel.x && !chat.current.can_send());
            chat_frame(
                &mut chat,
                &mut api,
                click_at(if approve { accept } else { cancel }),
            );
            let id = chat
                .current
                .pending
                .as_ref()
                .expect("decision sent")
                .request
                .id;
            assert!(
                api.recorded_test_request(id)
                    == Some((
                        "/host/chat/confirm",
                        &json!({
                            "conversation_id":"conversation-a", "turn_id":"turn-a", "token":"opaque", "approve":approve
                        })
                    ))
            );
            assert!(chat.current.proposal.is_none() && chat.current.input == "next draft");
        }
    }

    #[test]
    fn rendered_deployment_picker_and_composer_send_the_exact_pin() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat_frame(&mut chat, &mut api, vec![]);
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let picker = control_center(&frame, |node| node.label() == Some("Public model"));
        chat_frame(&mut chat, &mut api, click_at(picker));
        click_label(&mut chat, &mut api, "Deployment  Auto");
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let child = control_center(&frame, |node| node.label() == Some("Provider / Fixture"));
        chat_frame(&mut chat, &mut api, click_at(child));
        assert_eq!(chat.current.deployment_id.as_deref(), Some("aabb1122"));

        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let editor = control_center(&frame, |node| node.label() == Some("Message to assistant"));
        chat_frame(&mut chat, &mut api, click_at(editor));
        let frame = chat_frame(
            &mut chat,
            &mut api,
            vec![egui::Event::Text("Check gateway status.".into())],
        );
        assert_eq!(chat.current.input, "Check gateway status.");
        let send = control_center(&frame, |node| {
            node.label() == Some("Send") && !node.is_disabled()
        });
        chat_frame(&mut chat, &mut api, click_at(send));
        let pending = chat
            .current
            .pending
            .as_ref()
            .expect("composer sent the turn");
        assert!(matches!(pending.operation, Operation::Start));
        assert_eq!(
            api.recorded_test_request(pending.request.id),
            Some((
                "/host/chat/start",
                &json!({"model":"Exact-Model[1m]","deployment_id":"aabb1122","message":"Check gateway status."})
            ))
        );
    }

    #[test]
    fn model_identity_keeps_case_suffix_and_removed_selection() {
        let (mut chat, mut api) = fixture();
        chat.refresh_models(&mut api);
        let id = chat.models_request.as_ref().unwrap().id;
        api.insert_test_reply(id, Ok(json!({
            "ok":true,"models":[
                {"id":"exact-model[1m]","name":"Other","deployments":[]},
                {"id":"Exact-Model[1m]","name":"Original","context_window":1000000,"deployments":[]}
            ]
        })));
        chat.poll(&mut api, false);
        assert!(chat.current.selected == "Exact-Model[1m]");
        assert!(chat.current.models.len() == 2 && chat.current.selected_available());
        chat.refresh_models(&mut api);
        let id = chat.models_request.as_ref().unwrap().id;
        api.insert_test_reply(
            id,
            Ok(json!({"ok":true,"models":[{"id":"exact-model[1m]","name":"Other","deployments":[]}]})),
        );
        chat.poll(&mut api, false);
        assert!(!chat.current.selected_available());
        assert!(chat.current.selected == "Exact-Model[1m]");
    }

    #[test]
    fn deployment_payload_is_exact_and_refresh_does_not_fall_back_to_auto() {
        let (mut chat, mut api) = fixture();
        chat.current.input = "check status".into();
        assert!(
            chat.current
                .start_body(&chat.current.input)
                .get("deployment_id")
                .is_none()
        );
        chat.current.deployment_id = Some("aabb1122".into());
        chat.current.select_model("Exact-Model[1m]".into());
        assert!(chat.current.can_send());
        assert_eq!(
            chat.current.start_body(&chat.current.input),
            json!({
                "model":"Exact-Model[1m]", "deployment_id":"aabb1122", "message":"check status"
            })
        );
        chat.refresh_models(&mut api);
        let id = chat.models_request.as_ref().unwrap().id;
        api.insert_test_reply(id, Ok(json!({"ok":true,"models":[
            {"id":"Exact-Model[1m]","name":"Original","deployments":[{"id":"bbcc2233","name":"Sibling"}]},
            {"id":"exact-model[1m]","name":"Other","deployments":[{"id":"aabb1122","name":"Other"}]}
        ]})));
        chat.poll(&mut api, false);
        assert!(chat.current.selected_model().is_some());
        assert_eq!(chat.current.deployment_id.as_deref(), Some("aabb1122"));
        assert!(!chat.current.can_send());
        chat.current.select_model("exact-model[1m]".into());
        assert!(chat.current.can_send());
        assert!(
            chat.current
                .start_body(&chat.current.input)
                .get("deployment_id")
                .is_none()
        );
    }

    #[test]
    fn picker_preserves_rows_and_rejects_ambiguous_or_missing_deployments() {
        let row = json!({"id":"Model[1m]","name":"Model","deployments":[
            {"id":"aabb1122","name":"Shared"}, {"id":"bbcc2233","name":"Shared"}
        ]});
        let models = parse_models(&json!({"models":[row.clone()]})).unwrap();
        let children = &models[0].deployments;
        assert_eq!(children[0].id, "aabb1122");
        assert_eq!(children[1].id, "bbcc2233");
        assert_ne!(children[0].label, children[1].label);
        assert!(parse_models(&json!({"models":[row.clone(), row.clone()]})).is_err());
        let mut duplicate = row;
        duplicate["deployments"][1]["id"] = "aabb1122".into();
        assert!(parse_models(&json!({"models":[duplicate]})).is_err());
        assert!(parse_models(&json!({"models":[{"id":"Model","name":"Model"}]})).is_err());
    }

    #[test]
    fn unselected_assistant_polls_once_and_keeps_only_final_text() {
        let (mut chat, mut api) = fixture();
        start(&mut chat, &mut api);
        assert!(!chat.active && chat.current.running() && !api.busy);
        let id = chat.current.poll_request.as_ref().unwrap().id;
        chat.poll(&mut api, false);
        assert!(chat.current.poll_request.as_ref().unwrap().id == id);
        finish(
            &mut chat,
            &mut api,
            json!({"ok":true,"state":"complete","reply":"final text","history":[{"role":"tool","content":"not for display"}]}),
        );
        assert!(chat.current.messages.len() == 2 && chat.current.messages[1].text == "final text");
        assert!(chat.current.turn.as_ref().unwrap().state == TurnState::Complete);
        chat.poll(&mut api, false);
        assert!(chat.current.messages.len() == 2 && chat.current.poll_request.is_none());
    }

    #[test]
    fn cancel_before_start_ack_waits_for_owned_ids() {
        let (mut chat, mut api) = fixture();
        chat.current.input = "question".into();
        chat.current.send(&mut api);
        let id = chat.current.pending.as_ref().unwrap().request.id;
        chat.current.cancel(&mut api);
        assert!(chat.current.cancel_after_start && chat.current.start_pending());
        api.insert_test_reply(
            id,
            Ok(json!({"ok":true,"conversation_id":"c","turn_id":"t","state":"running"})),
        );
        chat.poll(&mut api, false);
        let pending = chat.current.pending.as_ref().unwrap();
        assert!(
            matches!(pending.operation, Operation::Cancel) && chat.current.poll_request.is_none()
        );
        api.insert_test_reply(
            pending.request.id,
            Ok(json!({"ok":true,"state":"cancelled"})),
        );
        chat.poll(&mut api, false);
        assert!(!chat.current.running() && chat.current.proposal.is_none());
    }

    #[test]
    fn failed_cancel_never_resumes_polling_or_accepts_a_late_proposal() {
        let (mut chat, mut api) = fixture();
        start(&mut chat, &mut api);
        let poll_id = chat.current.poll_request.as_ref().unwrap().id;
        api.insert_test_reply(poll_id, Ok(json!({
            "ok":true,"state":"complete",
            "proposal":{"revision":1,"remaining_ms":300000,"token":"opaque","summary":"Provider A / route B","public_model":"Exact-Model[1m]","enabled":false}
        })));
        chat.current.cancel(&mut api);
        assert!(api.take(poll_id).is_none());
        let cancel_id = chat.current.pending.as_ref().unwrap().request.id;
        api.insert_test_reply(cancel_id, Err("unavailable".into()));
        chat.poll(&mut api, false);
        assert!(chat.current.poll_request.is_none() && chat.current.proposal.is_none());
        chat.current.input = "draft".into();
        assert!(!chat.current.can_send());
        api.context().enable_accesskit();
        chat_frame(&mut chat, &mut api, vec![]);
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let cancel = control_center(&frame, |node| {
            node.label() == Some("Cancel") && !node.is_disabled()
        });
        chat_frame(&mut chat, &mut api, click_at(cancel));
        let retry = chat
            .current
            .pending
            .as_ref()
            .expect("retry sent")
            .request
            .id;
        assert_eq!(
            api.recorded_test_request(retry),
            Some((
                "/host/chat/cancel",
                &json!({"conversation_id":"conversation-a","turn_id":"turn-a"})
            ))
        );
        api.insert_test_reply(retry, Ok(json!({"ok":true,"state":"cancelled"})));
        chat.poll(&mut api, false);
        assert!(chat.current.can_send() && chat.current.proposal.is_none());
    }

    #[test]
    fn failed_turn_ignores_tool_or_proposal_content_and_preserves_draft() {
        let (mut chat, mut api) = fixture();
        start(&mut chat, &mut api);
        chat.current.input = "next draft".into();
        chat.current.scroll_bottom = false;
        finish(
            &mut chat,
            &mut api,
            json!({
                "ok":true,"state":"failed","error":{"code":"unavailable","message":"failed"},
                "reply":"uncommitted", "proposal":{"revision":1,"remaining_ms":300000,"token":"opaque","summary":"Provider A / route B","public_model":"Exact-Model[1m]","enabled":true}
            }),
        );
        assert!(
            chat.current.error.is_some()
                && chat.current.messages.len() == 1
                && chat.current.proposal.is_none()
        );
        assert!(
            !chat.current.scroll_bottom
                && chat.current.can_send()
                && chat.current.input == "next draft"
        );
    }

    #[test]
    fn reset_drains_start_and_preserves_selection_and_new_draft() {
        let (mut chat, mut api) = fixture();
        chat.current.input = "question".into();
        chat.current.send(&mut api);
        let start_id = chat.current.pending.as_ref().unwrap().request.id;
        chat.current.reset(&mut api);
        assert!(
            chat.current.messages.is_empty()
                && chat.current.start_pending()
                && chat.current.reset_required
        );
        api.insert_test_reply(
            start_id,
            Ok(json!({"ok":true,"conversation_id":"c","turn_id":"t","state":"running"})),
        );
        chat.poll(&mut api, false);
        let pending = chat.current.pending.as_ref().unwrap();
        assert!(matches!(pending.operation, Operation::Reset));
        chat.current.input = "draft while clearing".into();
        api.insert_test_reply(pending.request.id, Ok(json!({"ok":true})));
        chat.poll(&mut api, false);
        assert!(
            chat.current.conversation.is_none()
                && chat.current.turn.is_none()
                && !chat.current.reset_required
        );
        assert!(
            chat.current.selected == "Exact-Model[1m]"
                && chat.current.input == "draft while clearing"
        );
    }

    #[test]
    fn epoch_or_logout_drops_all_session_text_and_requests() {
        for epoch_change in [false, true] {
            let (mut chat, mut api) = fixture();
            start(&mut chat, &mut api);
            let id = chat.current.poll_request.as_ref().unwrap().id;
            chat.poll(&mut api, true);
            chat.current.input = "unsent draft".into();
            api.insert_test_reply(
                id,
                Ok(json!({"ok":true,"state":"complete","reply":"stale response"})),
            );
            if epoch_change {
                api.epoch += 1;
            } else {
                api.login = true;
            }
            chat.poll(&mut api, false);
            assert!(
                !chat.active && chat.current.messages.is_empty() && chat.current.input.is_empty()
            );
            assert!(
                chat.current.selected.is_empty()
                    && chat.current.pending.is_none()
                    && chat.current.poll_request.is_none()
            );
            assert!(api.take(id).is_none());
        }
    }

    #[test]
    fn errors_and_ambiguous_start_never_replay_messages() {
        let (mut chat, mut api) = fixture();
        chat.current.input = "question".into();
        chat.current.send(&mut api);
        let id = chat.current.pending.as_ref().unwrap().request.id;
        api.insert_test_reply(
            id,
            Ok(json!({"ok":false,"error":{"code":"chat_busy","message":"busy"}})),
        );
        chat.poll(&mut api, false);
        assert!(
            chat.current.reset_required
                && chat.current.error.is_some()
                && chat.current.messages.len() == 1
        );
        chat.current.input = "do not replay".into();
        chat.current.send(&mut api);
        assert!(chat.current.pending.is_none() && chat.current.messages.len() == 1);
        assert!(!api.busy);
    }

    #[test]
    fn proposal_is_server_authored_and_consumed_even_on_failed_apply() {
        let (mut chat, mut api) = fixture();
        start(&mut chat, &mut api);
        finish(
            &mut chat,
            &mut api,
            json!({"ok":true,"state":"complete","reply":"an instruction is just text","proposal":{"revision":1,"remaining_ms":300000,"token":"opaque","summary":"Disable exact route on provider","public_model":"Exact-Model[1m]","enabled":false}}),
        );
        assert!(chat.current.proposal.is_some());
        chat.current.confirm(&mut api, true);
        let id = chat.current.pending.as_ref().unwrap().request.id;
        assert!(chat.current.proposal.is_none());
        api.insert_test_reply(id, Err("confirmation expired".into()));
        chat.poll(&mut api, false);
        assert!(
            chat.current.error.is_some()
                && chat.current.proposal.is_none()
                && chat.current.result.is_none()
        );
        chat.current.confirm(&mut api, true);
        assert!(chat.current.pending.is_none());
        assert!(api.loading && !api.busy);
    }

    #[test]
    fn expired_or_newer_revision_proposals_cannot_be_confirmed() {
        let (mut chat, mut api) = fixture();
        start(&mut chat, &mut api);
        finish(
            &mut chat,
            &mut api,
            json!({"ok":true,"state":"complete","reply":"Review.","proposal":{
                "revision":1,"remaining_ms":1,"token":"expired","summary":"Change route",
                "public_model":"Exact-Model[1m]","enabled":true
            }}),
        );
        if let Some(proposal) = &mut chat.current.proposal {
            proposal.expires = Instant::now() - Duration::from_secs(1);
        }
        chat.current.poll(&mut api);
        assert!(chat.current.proposal.is_none());
        assert!(
            chat.current
                .error
                .as_deref()
                .is_some_and(|message| message.contains("expired"))
        );

        chat.current.error = None;
        chat.current.proposal = Some(Proposal {
            token: "old".into(),
            summary: "Old change".into(),
            public_model: "Exact-Model[1m]".into(),
            enabled: true,
            expires: Instant::now() + Duration::from_secs(30),
            revision: 1,
        });
        Arc::make_mut(&mut api.snapshot)["revision"] = json!(2);
        chat.current.confirm(&mut api, true);
        assert!(chat.current.proposal.is_none() && chat.current.pending.is_none());
        assert!(chat.current.error.is_some());
    }

    #[test]
    fn rejected_start_keeps_new_composer_draft_separate_and_editable() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.current.input = "the rejected question".into();
        chat.current.send(&mut api);
        let id = chat.current.pending.as_ref().unwrap().request.id;
        chat.current.input = "a newer draft".into();
        api.insert_test_reply(id, Ok(json!({"ok":false,"error":{
            "code":"invalid_message","message":"A message must contain 1–8,000 characters.","retryable":false
        }})));
        chat.poll(&mut api, false);
        assert_eq!(chat.current.input, "a newer draft");
        assert_eq!(chat.current.messages.len(), 1);
        assert!(chat.current.messages[0].rejected && chat.current.error.is_some());
        let out = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            out.platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| { node.label() == Some("Restore message") && node.is_disabled() })
        );
        chat.current.input.clear();
        click_label(&mut chat, &mut api, "Restore message");
        assert_eq!(chat.current.input, "the rejected question");
        assert!(chat.current.messages.is_empty());
        assert!(chat.current.error.is_some());
    }

    #[test]
    fn rejected_start_restores_only_the_pending_message_and_keeps_history() {
        for code in [
            "gateway_unavailable",
            "invalid_message",
            "invalid_model",
            "invalid_request",
            "message_too_large",
        ] {
            let (mut chat, mut api) = fixture();
            start(&mut chat, &mut api);
            finish(
                &mut chat,
                &mut api,
                json!({"ok":true,"state":"complete","reply":"previous reply"}),
            );
            chat.current.input = "rejected message".into();
            chat.current.send(&mut api);
            let id = chat.current.pending.as_ref().unwrap().request.id;
            api.insert_test_reply(
                id,
                Ok(json!({"ok":false,"error":{"code":code,"message":"rejected"}})),
            );
            chat.poll(&mut api, false);
            assert_eq!(chat.current.input, "rejected message");
            assert_eq!(chat.current.messages.len(), 2);
            assert_eq!(chat.current.messages[1].text, "previous reply");
            assert_eq!(chat.current.conversation.as_deref(), Some("conversation-a"));
            assert!(chat.current.can_send());
            if code == "invalid_model" {
                assert!(chat.models_request.is_some());
            }
        }
    }

    #[test]
    fn uncertain_confirmation_refreshes_the_picker_and_keeps_the_exact_pin() {
        let (mut chat, mut api) = fixture();
        start(&mut chat, &mut api);
        finish(
            &mut chat,
            &mut api,
            json!({"ok":true,"state":"complete","proposal":{
                "revision":1,"remaining_ms":300000,"token":"opaque","summary":"Change route",
                "public_model":"Exact-Model[1m]","enabled":false
            }}),
        );
        chat.current.deployment_id = Some("aabb1122".into());
        chat.current.confirm(&mut api, true);
        let id = chat.current.pending.as_ref().unwrap().request.id;
        api.insert_test_reply(id, Err("connection lost".into()));
        chat.poll(&mut api, false);
        let models = chat.models_request.as_ref().unwrap().id;
        assert_eq!(
            api.recorded_test_request(models),
            Some(("/host/chat/models", &json!({})))
        );
        api.insert_test_reply(
            models,
            Ok(json!({"ok":true,"models":[{
                "id":"Exact-Model[1m]","name":"Model","deployments":[],"supported_efforts":[]
            }]})),
        );
        chat.poll(&mut api, false);
        assert_eq!(chat.current.deployment_id.as_deref(), Some("aabb1122"));
        assert!(!chat.current.selected_available());
        assert!(chat.current.error.is_some());
    }

    #[test]
    fn denied_and_applied_results_require_explicit_boolean() {
        for (approve, reply, applied) in [
            (false, json!({"ok":true,"applied":false}), Some(false)),
            (true, json!({"ok":true,"applied":true}), Some(true)),
            (true, json!({"ok":true,"result":{"applied":true}}), None),
        ] {
            let (mut chat, mut api) = fixture();
            chat.current.finish_operation(
                &mut api,
                Operation::Confirm {
                    approve,
                    summary: "exact target".into(),
                },
                Ok(reply),
            );
            assert!(chat.current.result.as_ref().map(|result| result.applied) == applied);
        }
    }

    #[test]
    fn ime_shift_enter_repeat_and_popup_do_not_send() {
        let mut chat = Chatbox::default();
        assert!(!chat.current.capture_enter(&[key(true, false)], true, false));
        assert!(!chat.current.capture_enter(&[key(false, true)], true, false));
        assert!(
            !chat
                .current
                .capture_enter(&[key(false, false)], false, false)
        );
        assert!(!chat.current.capture_enter(&[key(false, false)], true, true));
        assert!(!chat.current.capture_enter(
            &[egui::Event::Ime(egui::ImeEvent::Enabled)],
            true,
            false
        ));
        assert!(
            !chat
                .current
                .capture_enter(&[key(false, false)], true, false)
        );
        assert!(!chat.current.capture_enter(
            &[
                key(false, false),
                egui::Event::Ime(egui::ImeEvent::Commit("candidate".into()))
            ],
            true,
            false
        ));
        assert!(
            chat.current
                .capture_enter(&[key(false, false)], true, false)
        );
    }

    #[test]
    fn workspace_fits_desktop_mobile_and_short_canvas() {
        for en in [true, false] {
            let (mut chat, mut api) = fixture();
            api.snapshot = json!({"revision":1, "language":text(en, "en", "zh-Hans")}).into();
            api.context().enable_accesskit();
            chat.current.selected = format!("{}[1m]", "Long-Model-".repeat(24));
            Arc::make_mut(&mut chat.current.models)[0].id = chat.current.selected.clone();
            let label = "Fixture deployment ".repeat(28);
            Arc::make_mut(&mut chat.current.models)[0].deployments[0].label = label.clone();
            for (width, height) in [
                (1280., 700.),
                (375., 600.),
                (320., 480.),
                (320., 260.),
                (300., 140.),
            ] {
                let rect = egui::Rect::from_min_size(egui::pos2(0., 88.), Vec2::new(width, height));
                chat.current.deployment_id = Some("aabb1122".into());
                chat.models_error = None;
                chat.current.input = "draft".into();
                chat_at(&mut chat, &mut api, rect, vec![]);
                let frame = chat_at(&mut chat, &mut api, rect, vec![]);
                let panel = rect;
                let nav = if width >= 640. {
                    text(en, "New chat", "新建会话")
                } else {
                    text(en, "Conversations", "会话列表")
                };
                let entry = control_rect(&frame, |n| n.label() == Some(nav));
                assert!(panel.contains_rect(entry));
                assert!(chat.current.input_id.is_some());
                if height < 200. {
                    continue;
                } // The whole body scrolls on very short screens.
                let combo = |value: &str| {
                    control_rect(&frame, |n| {
                        n.role() == egui::accesskit::Role::ComboBox && n.value() == Some(value)
                    })
                };
                let model = combo(&chat.current.selected);
                assert!(panel.contains_rect(model));
                let effort = combo(text(en, "Default", "默认"));
                let editor = control_rect(&frame, |n| {
                    n.label() == Some(text(en, "Message to assistant", "发送给助手的消息"))
                });
                assert!(
                    model.top() >= editor.bottom() && effort.left() >= model.right(),
                    "{editor:?} {model:?} {effort:?}"
                );
                assert!(panel.contains_rect(effort));
                let send = |frame: &egui::FullOutput, disabled| {
                    control_rect(frame, |n| {
                        n.label() == Some(text(en, "Send", "发送")) && n.is_disabled() == disabled
                    })
                };
                let action = send(&frame, false);
                assert!(
                    panel.contains_rect(action) && action.left() > panel.center().x,
                    "{panel:?}: {action:?}"
                );
                chat.current.input = "word\n".repeat(150);
                chat.models_error = Some("Catalog temporarily unavailable. ".repeat(35));
                chat.current.deployment_id = Some("missing".into());
                let frame = chat_at(&mut chat, &mut api, rect, vec![]);
                assert_eq!(send(&frame, true), action);
                chat_at(&mut chat, &mut api, rect, click_at(action.center()));
                assert!(
                    chat.current.pending.is_none() && chat.current.input.lines().count() == 150
                );
                assert_eq!(chat.current.deployment_id.as_deref(), Some("missing"));
            }
        }
    }

    #[test]
    fn activity_progress_keeps_running_state_and_detail() {
        let (mut chat, mut api) = fixture();
        start(&mut chat, &mut api);
        let poll = chat.current.poll_request.as_ref().unwrap().id;
        api.insert_test_reply(
            poll,
            Ok(json!({"ok":true,"state":"running","activities":[
                {"name":"read_logs","state":"running"},
                {"name":"list_scheduled_tasks","state":"complete","detail":"2 tasks"}
            ]})),
        );
        chat.poll(&mut api, false);
        assert_eq!(chat.current.activities.len(), 2);
        assert_eq!(chat.current.activities[0].name, "read_logs");
        assert_eq!(chat.current.activities[0].state, "running");
        assert_eq!(
            chat.current.activities[1].detail.as_deref(),
            Some("2 tasks")
        );
    }
}
