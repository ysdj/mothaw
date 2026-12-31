//! Session-owned app chat. This view sends text and opaque confirmation tokens,
//! never assistant/tool history or an IPC action assembled from model output.

mod tasks;

use crate::{SemiboldText, api::Api, kit, theme::ThemeTokens};
use eframe::egui::{self, RichText, Vec2};
use serde_json::{Value, json};
use shadcn_egui::{
    Icon, components::icon::paint_icon, components::select::Select, icons::lucide, style::Rung,
};
use std::{collections::HashSet, sync::Arc, time::Duration};
use web_time::Instant;

const POLL_INTERVAL: Duration = Duration::from_millis(700);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TURN_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_MESSAGE_CHARS: usize = 8_000;
const MAX_DISPLAY_BYTES: usize = 512 * 1024;
const MAX_DISPLAY_MESSAGES: usize = 80;
const STARTER_HEIGHT: f32 = 36.;
const INPUT_HEIGHT: f32 = 48.;
const ROUTE_FIELD_HEIGHT: f32 = 42.;
const COMPOSER_PAD: i8 = 10;
const COMPOSER_STROKE: f32 = 1.;
const MAX_CHAT_WIDTH: f32 = 920.;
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

struct DisplayMessage {
    user: bool,
    text: String,
    task: Option<tasks::Draft>,
}

impl DisplayMessage {
    fn show(&self, ui: &mut egui::Ui, en: bool) {
        let tokens = ui.tokens();
        let align = if self.user {
            egui::Align::RIGHT
        } else {
            egui::Align::LEFT
        };
        ui.add_space(10.);
        ui.with_layout(egui::Layout::top_down(align), |ui| {
            let name = if self.user {
                text(en, "You", "你")
            } else {
                text(en, "Assistant", "助手")
            };
            ui.label(
                RichText::new(name)
                    .semibold()
                    .size(kit::CAPTION_SIZE)
                    .color(tokens.muted_foreground),
            );
            let body = egui::Label::new(
                RichText::new(&self.text)
                    .size(14.)
                    .color(tokens.card_foreground),
            )
            .halign(egui::Align::LEFT)
            .wrap()
            .selectable(true);
            if self.user {
                ui.set_max_width(ui.available_width() * 0.88);
                egui::Frame::NONE
                    .fill(tokens.secondary)
                    .corner_radius(kit::radius(ui.ctx(), Rung::Md))
                    .inner_margin(egui::Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.add(body);
                    });
            } else {
                ui.add(body);
            }
        });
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
    history_open: bool,
    delete_confirming: Option<u64>,
    tasks: tasks::Tasks,
    models_request: Option<Request>,
    models_error: Option<String>,
}

#[derive(Default)]
struct Conversation {
    local_id: u64,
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
    input: String,
    input_id: Option<egui::Id>,
    editor_generation: u64,
    composing: bool,
    focus_input: bool,
    scroll_bottom: bool,
    review_task: Option<tasks::Draft>,
    proposal: Option<Proposal>,
    activities: Vec<(String, String)>,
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

fn route_field(ui: &mut egui::Ui, label: &str, width: f32, select: Select<'_>) -> egui::Response {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.;
        ui.label(
            RichText::new(label)
                .size(kit::CAPTION_SIZE)
                .color(ui.tokens().muted_foreground),
        );
        let response = ui.add(select.width(width).size(crate::STATUS_SELECT_SIZE));
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_label(label));
        response
    })
    .inner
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

fn question_row(ui: &mut egui::Ui, icon: &Icon, question: &str) -> bool {
    let size = Vec2::new(ui.available_width(), STARTER_HEIGHT);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    shadcn_egui::components::shared::pressable(
        &mut response,
        shadcn_egui::components::shared::ActivationKeys::Button,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, question));
    let tokens = ui.tokens();
    let radius = kit::radius(ui.ctx(), Rung::Sm);
    let fill = if response.hovered() {
        tokens.menu_hover()
    } else {
        tokens.background
    };
    ui.painter().rect(
        rect,
        radius,
        fill,
        egui::Stroke::new(kit::hairline(ui.ctx()), tokens.border),
        egui::StrokeKind::Inside,
    );
    if response.has_focus() {
        kit::focus_ring(ui, rect, radius);
    }
    let left = rect.left_center() + Vec2::new(17., 0.);
    let right = rect.right_center() - Vec2::new(16., 0.);
    for (center, glyph) in [(left, icon), (right, &lucide::CORNER_DOWN_LEFT)] {
        paint_icon(
            ui.painter(),
            egui::Rect::from_center_size(center, Vec2::splat(15.)),
            glyph,
            tokens.muted_foreground,
            1.8,
        );
    }
    let label_rect =
        egui::Rect::from_min_max(rect.min + Vec2::new(33., 0.), rect.max - Vec2::new(30., 0.));
    if kit::truncated_line(
        ui,
        label_rect,
        question,
        egui::FontId::proportional(crate::UI_FONT_SIZE),
        tokens.foreground,
    ) {
        kit::tooltip(ui, &response, question);
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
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
            // The same upstream model can be deployed more than once.
            let label = if name == id {
                name
            } else {
                format!("{id} · {name}")
            };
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
        expires: received.checked_add(Duration::from_millis(value["remaining_ms"].as_u64().ok_or(())?)).ok_or(())?,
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
        self.history_open = false;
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
        self.history_open = false;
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
            && !self.input.trim().is_empty()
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
            user: true,
            text: message,
            task: None,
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
        self.messages.clear();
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
                self.current.focus_input = !self.history_open && !self.tasks.open;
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
    fn poll(&mut self, api: &mut Api) {
        if self.proposal.as_ref().is_some_and(|proposal| {
            Instant::now() >= proposal.expires
                || api.snapshot["revision"].as_u64().is_some_and(|revision| revision != proposal.revision)
        }) {
            self.proposal = None;
            self.error = Some(text(api.english(),
                "The route confirmation expired or settings changed. Ask for a new proposal.",
                "线路确认已过期或配置已变化，请重新请求操作建议。",
            ).into());
        }
        if let Some(proposal) = &self.proposal {
            api.context().request_repaint_after(proposal.expires.saturating_duration_since(Instant::now()));
        }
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
                match successful(reply).and_then(|value| self.accept_poll(&value, api.english(), request.sent)) {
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
            && matches!(value["error"]["code"].as_str(), Some(
                "invalid_request" | "gateway_unavailable" | "invalid_model" | "invalid_message"
            ))
    }

    fn restore_rejected_start(&mut self, api: &mut Api, reply: Result<Value, String>) {
        self.error = successful(reply).err();
        self.reset_required = false;
        if self.messages.last().is_some_and(|message| message.user) {
            let message = self.messages.pop().expect("pending user message");
            if self.input.is_empty() {
                self.input = message.text;
            } else {
                self.input = format!("{}\n{}", message.text, self.input);
            }
            self.clear_editor(api.context());
            self.focus_input = true;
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
                Some((
                    required_string(activity, "name", 256).ok()?,
                    required_string(activity, "state", 128).ok()?,
                ))
            })
            .collect();
        self.proposal = proposal;
        self.turn.as_mut().expect("owned running turn").state = state;
        if task.is_some() || reply.as_ref().is_some_and(|reply| !reply.is_empty()) {
            self.messages.push(DisplayMessage {
                user: false,
                text: reply.unwrap_or_default(),
                task,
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
        egui::Frame::NONE
            .inner_margin(kit::page_inset(ui.available_width()))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    let size = Vec2::new(
                        ui.available_width().min(MAX_CHAT_WIDTH),
                        ui.available_height(),
                    );
                    ui.allocate_ui_with_layout(
                        size,
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            self.contents(ui, api);
                        },
                    );
                });
            });
    }

    fn contents(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        ui.set_min_size(ui.available_size());
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        if !self.history_open {
            self.delete_confirming = None;
        }
        let en = api.english();
        if self.tasks.open {
            if self.tasks.show(ui, api) {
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
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.;
            if self.history_open
                && kit::tool_button(
                    ui,
                    &lucide::ARROW_LEFT,
                    text(en, "Back to chat", "返回对话"),
                    true,
                )
                .clicked()
            {
                self.history_open = false;
                self.current.focus_input = true;
            }
            let title = if self.history_open {
                text(en, "Conversations", "会话列表").to_owned()
            } else {
                self.current.title(en)
            };
            let tools = if self.history_open { 1. } else { 4. };
            let width = (ui.available_width() - tools * (kit::TOOL_SIZE + 5.)).max(0.);
            ui.add_sized(
                [width, kit::TOOL_SIZE],
                egui::Label::new(RichText::new(title).size(kit::TITLE_SIZE).semibold())
                    .halign(egui::Align::LEFT)
                    .truncate(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if kit::tool_button(
                    ui,
                    &lucide::SQUARE_PEN,
                    text(en, "New chat", "新建会话"),
                    self.current.empty() || self.recent.len() + 1 < MAX_CHATS,
                )
                .clicked()
                {
                    self.new_chat(ui.ctx());
                }
                if self.history_open {
                    return;
                }
                let history = if self.recent.iter().any(|chat| chat.proposal.is_some()) {
                    &lucide::MESSAGE_SQUARE_DOT
                } else {
                    &lucide::HISTORY
                };
                if kit::tool_button(ui, history, text(en, "Conversations", "会话列表"), true)
                    .clicked()
                {
                    self.current.blur(ui.ctx());
                    self.history_open = true;
                }
                if kit::tool_button(
                    ui,
                    &lucide::CALENDAR_CLOCK,
                    text(en, "Scheduled tasks", "定时任务"),
                    true,
                )
                .clicked()
                {
                    self.current.blur(ui.ctx());
                    self.tasks.open_list(api);
                }
                if kit::busy_tool_button(
                    ui,
                    &lucide::REFRESH_CW,
                    text(en, "Refresh models", "刷新模型"),
                    self.models_request.is_none(),
                    self.models_request.is_some(),
                )
                .clicked()
                {
                    self.refresh_models(api);
                }
            });
        });
        ui.add_space(4.);
        kit::divider(ui);
        if self.history_open {
            self.history(ui, api);
        } else {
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
        }
    }

    fn history(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let mut switch = None;
        let mut begin_delete = None;
        let mut confirm_delete = None;
        let mut cancel_delete = false;
        let en = api.english();
        crate::scroll::PersistentVertical::new()
            .id_salt("chat-history")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_max_width(
                    (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                );
                for (index, chat) in std::iter::once(&mut self.current)
                    .chain(&mut self.recent)
                    .enumerate()
                {
                    ui.push_id(chat.local_id, |ui| {
                        ui.horizontal(|ui| {
                            let status = if chat.proposal.is_some() {
                                Some(text(en, "Pending confirmation", "待确认"))
                            } else if chat.running() || chat.pending.is_some() {
                                Some(text(en, "Working…", "处理中…"))
                            } else if chat.reset_required {
                                Some(text(en, "Clear to continue", "请清空会话"))
                            } else if !chat.input.is_empty() {
                                Some(text(en, "Draft", "草稿"))
                            } else {
                                None
                            };
                            let mut title = chat.title(en);
                            if let Some(status) = status {
                                title = format!("{status}  {title}");
                            }
                            if self.delete_confirming == Some(chat.local_id) {
                                let delete = kit::Button::destructive(text(en, "Delete conversation", "删除会话"));
                                let cancel = kit::Button::secondary(text(en, "Cancel", "取消"));
                                let width = (ui.available_width() - delete.measured_width(ui)
                                    - cancel.measured_width(ui) - 2. * ui.spacing().item_spacing.x).max(0.);
                                ui.add_sized([width, kit::TOOL_SIZE], egui::Label::new(title).truncate());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if kit::Button::destructive(text(
                                            en,
                                            "Delete conversation",
                                            "删除会话",
                                        ))
                                        .enabled(chat.pending.is_none())
                                        .show(ui)
                                        .clicked()
                                        {
                                            confirm_delete = Some(chat.local_id);
                                        }
                                        if kit::Button::secondary(text(en, "Cancel", "取消"))
                                            .show(ui)
                                            .clicked()
                                        {
                                            cancel_delete = true;
                                        }
                                    },
                                );
                            } else {
                                let width = (ui.available_width()
                                    - kit::TOOL_SIZE
                                    - ui.spacing().item_spacing.x)
                                    .max(0.);
                                if kit::navigation_item(
                                    ui,
                                    Vec2::new(width, 36.),
                                    &lucide::MESSAGE_SQUARE_TEXT,
                                    &title,
                                    index == 0,
                                    kit::NavLabel::Full,
                                )
                                .clicked()
                                {
                                    switch = Some(index);
                                }
                                let can_delete = !chat.empty()
                                    && !chat.pending.as_ref().is_some_and(|p| {
                                        matches!(
                                            p.operation,
                                            Operation::Reset | Operation::Confirm { .. }
                                        )
                                    });
                                if kit::tool_button(
                                    ui,
                                    &lucide::TRASH_2,
                                    if index == 0 {
                                        text(en, "Delete current conversation", "删除当前会话")
                                    } else {
                                        text(en, "Delete conversation", "删除会话")
                                    },
                                    can_delete,
                                )
                                .clicked()
                                {
                                    begin_delete = Some(chat.local_id);
                                }
                            }
                        });
                    });
                }
            });
        if cancel_delete {
            self.delete_confirming = None;
        }
        if let Some(id) = begin_delete {
            self.delete_confirming = Some(id);
        }
        if let Some(id) = confirm_delete {
            if let Some(chat) = std::iter::once(&mut self.current)
                .chain(&mut self.recent)
                .find(|chat| chat.local_id == id)
            {
                chat.reset(api);
            }
            self.delete_confirming = None;
        }
        match switch {
            Some(0) => {
                self.delete_confirming = None;
                self.history_open = false;
                self.current.focus_input = true;
            }
            Some(i) => {
                self.delete_confirming = None;
                self.switch_chat(ui.ctx(), i - 1);
            }
            None => (),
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
            .unwrap_or(text(en, "New conversation", "新会话"))
            .chars()
            .take(80)
            .collect()
    }

    fn contents(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        refreshing: bool,
        models_error: Option<&str>,
    ) {
        // The input, both control rows and their outline stay together.
        let gap = ui.spacing().item_spacing.y;
        let composer_height = INPUT_HEIGHT
            + 2. * ROUTE_FIELD_HEIGHT
            + 2. * (COMPOSER_PAD as f32 + COMPOSER_STROKE + gap);
        let body_height = ui.available_height() - composer_height - gap;
        if body_height < 24. {
            crate::scroll::PersistentVertical::new()
                .id_salt("chatbox-short")
                .min_scrolled_height(0.)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(
                        (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                    );
                    self.transcript_content(ui, api, 0., refreshing, models_error);
                    self.composer(ui, api);
                });
        } else {
            crate::scroll::PersistentVertical::new()
                .id_salt("chatbox-transcript")
                .stick_to_bottom(true)
                .max_height(body_height)
                .min_scrolled_height(body_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    self.transcript_content(ui, api, body_height, refreshing, models_error)
                });
            self.composer(ui, api);
        }
    }

    fn model_picker(&mut self, ui: &mut egui::Ui, en: bool) {
        let mut index = self
            .models
            .iter()
            .position(|model| model.id == self.selected)
            .unwrap_or(self.models.len());
        let missing = !self.selected.is_empty() && index == self.models.len();
        let effort_width = (ui.available_width() * 0.38).clamp(88., 122.);
        let width = (ui.available_width() - effort_width - ui.spacing().item_spacing.x).max(0.);
        ui.spacing_mut().item_spacing.y = 4.;
        ui.allocate_ui(Vec2::new(ui.available_width(), ROUTE_FIELD_HEIGHT), |ui| {
            let labels = self
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>();
            let response = route_field(
                ui,
                text(en, "Public model", "公开模型"),
                width,
                Select::new("chatbox-model", &mut index, &labels)
                    .placeholder(if missing {
                        text(en, "Model unavailable", "所选模型不可用")
                    } else {
                        text(en, "Choose model", "选择模型")
                    })
                    .invalid(missing)
                    .enabled(!labels.is_empty()),
            );
            if response.changed()
                && let Some(model) = self.models.get(index)
            {
                self.select_model(model.id.clone());
            }
            if let Some(model) = self.selected_model() {
                let detail = if let Some(window) = model.context_window {
                    format!(
                        "{}\n{}\n{}: {window}",
                        model.name,
                        model.id,
                        text(en, "Context window", "上下文窗口")
                    )
                } else {
                    format!("{}\n{}", model.name, model.id)
                };
                kit::tooltip(ui, &response, &detail);
            } else if missing {
                kit::tooltip(ui, &response, &self.selected);
            }
            let efforts = self
                .selected_model()
                .map_or(&[][..], |m| m.efforts.as_slice());
            let labels = std::iter::once(text(en, "Default", "默认强度"))
                .chain(efforts.iter().map(|level| effort_label(en, level)))
                .collect::<Vec<_>>();
            let mut index = efforts
                .iter()
                .position(|level| Some(level) == self.effort.as_ref())
                .map_or(0, |i| i + 1);
            let name = text(en, "Reasoning effort", "思考强度");
            let response = route_field(
                ui,
                name,
                effort_width,
                Select::new("chatbox-effort", &mut index, &labels).enabled(!efforts.is_empty()),
            );
            kit::tooltip(ui, &response, name);
            if response.changed() {
                self.effort = index.checked_sub(1).and_then(|i| efforts.get(i)).cloned();
            }
        });
    }

    fn deployment_picker(&mut self, ui: &mut egui::Ui, en: bool, width: f32) {
        let Some(model) = self.selected_model() else {
            ui.allocate_space(Vec2::new(width, ROUTE_FIELD_HEIGHT));
            return;
        };
        let labels = std::iter::once(text(en, "Auto (normal routing)", "自动（正常路由）"))
            .chain(model.deployments.iter().map(|child| child.label.as_str()))
            .collect::<Vec<_>>();
        let mut index = self.deployment_id.as_ref().map_or(0, |pin| {
            model
                .deployments
                .iter()
                .position(|child| &child.id == pin)
                .map_or(labels.len(), |i| i + 1)
        });
        let unavailable = index == labels.len();
        let label = if self.deployment_id.is_some() {
            text(en, "Pinned", "固定部署")
        } else {
            text(en, "Deployment", "部署")
        };
        let response = route_field(
            ui,
            label,
            width,
            Select::new("chatbox-deployment", &mut index, &labels)
                .placeholder(text(en, "Deployment unavailable", "所选部署不可用"))
                .invalid(unavailable),
        );
        if let Some(pin) = &self.deployment_id {
            let detail = labels.get(index).copied().unwrap_or(pin);
            kit::tooltip(ui, &response, detail);
        } else {
            kit::tooltip(ui, &response, label);
        }
        if response.changed() && index < labels.len() {
            self.deployment_id = index
                .checked_sub(1)
                .map(|i| model.deployments[i].id.clone());
        }
    }

    fn starters(&mut self, ui: &mut egui::Ui, en: bool, height: f32) {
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
        let tokens = ui.tokens();
        let gap = ui.spacing().item_spacing.y;
        let list_height = (STARTER_HEIGHT + gap) * questions.len() as f32 + 28.;
        ui.add_space(((height - list_height) * 0.45).max(6.));
        ui.label(
            RichText::new(text(en, "Suggestions", "常用操作"))
                .size(kit::CAPTION_SIZE)
                .semibold()
                .color(tokens.muted_foreground),
        );
        for (icon, question) in questions {
            if question_row(ui, icon, question) {
                self.insert_suggestion(ui.ctx(), question);
            }
        }
    }

    fn insert_suggestion(&mut self, ctx: &egui::Context, question: &str) {
        if !self.input.is_empty() && !self.input.ends_with('\n') {
            self.input.push('\n');
        }
        self.input.push_str(question);
        self.focus_input = true;
        if let Some(id) = self.input_id {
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
        height: f32,
        refreshing: bool,
        models_error: Option<&str>,
    ) {
        let en = api.english();
        let scroll_bottom = std::mem::take(&mut self.scroll_bottom);
        ui.set_max_width((ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.));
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
                    "Model unavailable. Select another model or refresh.",
                    "所选模型不可用，请改选其他模型或刷新。",
                )
            } else {
                text(
                    en,
                    "No chat models available. Configure a route, then refresh.",
                    "没有可用对话模型，请配置线路后刷新。",
                )
            };
            kit::hint(ui, reason);
        } else if self.messages.is_empty()
            && self.pending.is_none()
            && !self.reset_required
            && models_error.is_none()
        {
            self.starters(ui, en, height);
        }
        for (i, message) in self.messages.iter().enumerate() {
            message.show(ui, en);
            if let Some(draft) = &message.task {
                if ui.push_id(i, |ui| draft.show(ui, en)).inner {
                    self.review_task = Some(draft.clone());
                }
            }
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
            for (name, state) in &self.activities {
                let activity = match (name.as_str(), state.as_str()) {
                    ("get_app_status", "complete") => {
                        text(en, "Checked gateway status", "已查看网关状态")
                    }
                    ("list_chat_models", "complete") => {
                        text(en, "Checked available models", "已查看可用模型")
                    }
                    ("list_routes", "complete") => text(en, "Checked routes", "已查看线路"),
                    ("draft_scheduled_task", "complete") => {
                        text(en, "Drafted a scheduled task", "已起草定时任务")
                    }
                    ("propose_route_toggle", "complete") => {
                        text(en, "Prepared a route change", "已拟定线路更改")
                    }
                    _ => continue,
                };
                kit::hint(ui, activity);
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
        if scroll_bottom {
            ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
        }
    }

    fn composer(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        let tokens = ui.tokens();
        let mut well = egui::Frame::NONE
            .fill(tokens.background)
            .stroke(egui::Stroke::new(COMPOSER_STROKE, tokens.input))
            .corner_radius(kit::radius(ui.ctx(), Rung::Md))
            .inner_margin(COMPOSER_PAD)
            .begin(ui);
        let focused = self.editor(&mut well.content_ui, api);
        if focused {
            well.frame.stroke.color = tokens.ring;
        }
        well.content_ui.horizontal(|ui| self.model_picker(ui, en));
        well.content_ui.horizontal(|ui| {
            let cancelling = self.can_cancel() || self.start_pending();
            let action = if cancelling {
                kit::Button::secondary(text(en, "Cancel", "取消")).icon(&lucide::SQUARE)
            } else {
                kit::Button::primary(text(en, "Send", "发送")).icon(&lucide::ARROW_UP)
            };
            let width =
                (ui.available_width() - ui.spacing().item_spacing.x - action.measured_width(ui))
                    .max(0.);
            self.deployment_picker(ui, en, width);
            if cancelling {
                let enabled = self.pending.is_none()
                    || self.start_pending() && !self.cancel_after_start && !self.reset_after_start;
                if action.enabled(enabled).show(ui).clicked() {
                    self.cancel(api);
                }
            } else {
                let send = action.enabled(self.can_send()).show(ui);
                kit::tooltip(
                    ui,
                    &send,
                    text(
                        en,
                        "Enter to send, Shift+Enter for a new line",
                        "Enter 发送，Shift+Enter 换行",
                    ),
                );
                if send.clicked() {
                    self.send(api);
                }
            }
        });
        well.end(ui);
    }

    fn editor(&mut self, ui: &mut egui::Ui, api: &mut Api) -> bool {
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
                        .hint_text(text(en, "Message the assistant…", "向助手提问…")),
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
                response.has_focus()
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

    fn fixture() -> (Chatbox, Api) {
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
                        label: "aabb1122 · Fixture".into(),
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

    fn chat_frame(chat: &mut Chatbox, api: &mut Api, events: Vec<egui::Event>) -> egui::FullOutput {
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

    fn control_rect(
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

    fn click_at(pos: egui::Pos2) -> Vec<egui::Event> {
        let mut events = vec![egui::Event::PointerMoved(pos)];
        events.extend([true, false].map(|pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }));
        events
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
        api.snapshot = json!({"revision":1, "language":text(en, "en", "zh-Hans"), "service":{"state":"running","route_count":2},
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
        let review = text(en, "Review changes", "检查待处理更改");
        let input = text(en, "Message to assistant", "发送给助手的消息");
        let has_footer = |out: &egui::FullOutput| {
            out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some(review))
        };
        let assistant = text(en, "Assistant", "助手");
        let logs = text(en, "Tasks and logs", "任务与日志");
        let nav_rect = |out: &egui::FullOutput, name: &str| {
            control_rect(out, |n| {
                n.label() == Some(name) && n.role() == egui::accesskit::Role::Button
            })
        };
        let out = frame(&mut app, size.x, vec![]);
        assert!(has_footer(&out));
        let entry = nav_rect(&out, assistant);
        let activity = nav_rect(&out, logs);
        if size.x < 760. {
            assert_eq!(entry.y_range(), activity.y_range());
            assert!(entry.left() >= activity.right() && entry.right() <= size.x + 1.);
        } else {
            assert_eq!(entry.x_range(), activity.x_range());
            assert!(entry.top() >= activity.bottom() && entry.right() <= 200.);
        }
        frame(&mut app, size.x, click_at(entry.center()));
        let out = frame(&mut app, size.x, vec![]);
        assert!(app.nav == crate::Nav::Assistant && app.page == crate::Page::Assistant);
        assert!(!has_footer(&out));
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        let buttons = nodes
            .iter()
            .filter(|(_, n)| n.label() == Some(assistant))
            .collect::<Vec<_>>();
        assert_eq!(buttons.len(), 1, "no second entry in the title bar");
        assert_eq!(buttons[0].1.toggled(), Some(egui::accesskit::Toggled::True));
        let sign_out = nav_rect(&out, text(en, "Sign out", "退出登录"));
        assert!(
            !entry.intersects(sign_out) && sign_out.bottom() <= size.y,
            "Assistant {entry:?}, sign out {sign_out:?} at {size:?}"
        );
        if size.x < 760. {
            for (nav, _) in app.icons {
                let entry = nav_rect(&out, nav.title(en));
                let caption = nav.caption(en);
                let (ink, clip) = out
                    .shapes
                    .iter()
                    .find_map(|clipped| match &clipped.shape {
                        egui::Shape::Text(shape)
                            if shape.galley.text() == caption
                                && entry.contains(clipped.clip_rect.center()) =>
                        {
                            Some((
                                shape.galley.rect.translate(shape.pos.to_vec2()),
                                clipped.clip_rect,
                            ))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing compact caption: {caption}"));
                assert!(
                    entry.contains_rect(ink) && clip.contains_rect(ink),
                    "{caption}: {ink:?} in {clip:?}"
                );
            }
        }
        let editor = control_rect(&out, |n| n.label() == Some(input));
        let rail = if size.x < 760. {
            0.
        } else {
            entry.right() + 10.
        };
        assert!(
            editor.left() >= rail && editor.width() > (size.x - rail).min(800.) - 100.,
            "{editor:?}"
        );
        app.chatbox.current.input = "draft".into();
        frame(&mut app, size.x, click_at(entry.center()));
        assert!(app.nav.title(en) == assistant && app.chatbox.current.input == "draft");
        let providers = nav_rect(&out, crate::Nav::Providers.title(en));
        frame(&mut app, size.x, click_at(providers.center()));
        let out = frame(&mut app, size.x, vec![]);
        assert!(app.nav == crate::Nav::Providers && has_footer(&out));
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
            assert!(!has_footer(&out) && app.chatbox.current.input == "draft");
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

    fn click_label(chat: &mut Chatbox, api: &mut Api, label: &str) {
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
        click_label(&mut chat, &mut api, "Refresh models");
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
        click_label(&mut chat, &mut api, "Conversations");
        assert!(chat.history_open);
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let entry = control_center(&out, |n| {
            n.label()
                .is_some_and(|s| s.starts_with("Pending confirmation"))
        });
        chat_frame(&mut chat, &mut api, click_at(entry));
        chat_frame(&mut chat, &mut api, vec![]);
        assert!(!chat.history_open && !chat.current.can_send());
        assert_eq!(chat.current.input_id, Some(first_input));
        assert!(chat.current.input == "first draft" && chat.recent[0].input == "second draft");
        assert!(chat.current.effort.as_deref() == Some("high") && chat.recent[0].effort.is_none());
        assert!(chat.current.deployment_id.is_some() && chat.recent[0].deployment_id.is_none());
        click_label(&mut chat, &mut api, "Conversations");
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let delete = control_center(&out, |node| node.label() == Some("Delete current conversation"));
        chat_frame(&mut chat, &mut api, click_at(delete));
        chat_frame(&mut chat, &mut api, vec![]);
        assert!(chat.current.pending.is_none());
        click_label(&mut chat, &mut api, "Delete conversation");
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
    fn handwritten_task_can_preview_before_it_is_named() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open_list(&mut api);
        let list = chat.tasks.request_id().unwrap();
        api.insert_test_reply(list, Ok(json!({"ok":true,"tasks":[]})));
        chat.poll(&mut api, false);

        click_label(&mut chat, &mut api, "Write script");
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let button_enabled = |out: &egui::FullOutput, label: &str| {
            let node = out
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .map(|(_, node)| node)
                .find(|node| node.label() == Some(label))
                .expect("task editor button is present");
            !node.is_disabled()
        };
        assert!(button_enabled(&out, "Run preview"));
        assert!(!button_enabled(&out, "Save paused"));
        assert!(!button_enabled(&out, "Save and enable"));
        click_label(&mut chat, &mut api, "Run preview");
        let preview = chat.tasks.request_id().unwrap();
        let draft = json!({"title":"","interval_minutes":60,"script":"gateway_state"});
        assert!(
            api.recorded_test_request(preview)
                == Some((
                    "/host/chat/tasks",
                    &json!({"action":"preview","draft":draft})
                ))
        );

        let out = chat_frame(&mut chat, &mut api, vec![]);
        let title = control_center(&out, |node| node.role() == egui::accesskit::Role::TextInput);
        chat_frame(&mut chat, &mut api, click_at(title));
        chat_frame(
            &mut chat,
            &mut api,
            vec![egui::Event::Text("Local check".into())],
        );
        assert_eq!(chat.tasks.request_id(), Some(preview));
        api.insert_test_reply(preview, Ok(json!({"ok":true,"result":"running"})));
        chat.poll(&mut api, false);
        assert!(chat.tasks.request_id().is_none());
        let out = chat_frame(&mut chat, &mut api, vec![]);
        assert!(button_enabled(&out, "Save and enable"));
        chat_frame(&mut chat, &mut api, click_at(title));
        chat_frame(&mut chat, &mut api, vec![egui::Event::Text(" A".into())]);
        let out = chat_frame(&mut chat, &mut api, vec![]);
        assert!(button_enabled(&out, "Save and enable"));
        let script = control_center(&out, |node| {
            node.role() == egui::accesskit::Role::MultilineTextInput
        });
        chat_frame(&mut chat, &mut api, click_at(script));
        chat_frame(&mut chat, &mut api, vec![egui::Event::Text(" ".into())]);
        let out = chat_frame(&mut chat, &mut api, vec![]);
        assert!(!button_enabled(&out, "Save and enable"));
        assert!(button_enabled(&out, "Save paused"));
        assert!(chat.tasks.request_id().is_none());
    }

    #[test]
    fn task_editor_needs_a_fresh_preview_and_an_explicit_save() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        start(&mut chat, &mut api);
        let draft = json!({"title":"Local check","interval_minutes":60,"script":"model_count"});
        finish(
            &mut chat,
            &mut api,
            json!({"ok":true,"state":"complete","task_draft":draft}),
        );
        chat_frame(&mut chat, &mut api, vec![]);
        click_label(&mut chat, &mut api, "Review script");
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
        assert!(disabled(&chat_frame(&mut chat, &mut api, vec![])));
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
        assert!(disabled(&chat_frame(&mut chat, &mut api, vec![])));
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
        let picker = control_center(&frame, |node| {
            node.role() == egui::accesskit::Role::ComboBox
                && node.value() == Some("Auto (normal routing)")
        });
        chat_frame(&mut chat, &mut api, click_at(picker));
        let frame = chat_frame(&mut chat, &mut api, vec![]);
        let child = control_center(&frame, |node| node.label() == Some("aabb1122 · Fixture"));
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
                let new_chat = control_rect(&frame, |n| {
                    n.label() == Some(text(en, "New chat", "新建会话"))
                });
                assert!(panel.contains_rect(new_chat), "{panel:?}: {new_chat:?}");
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
                let deployment = combo(&label);
                assert!(
                    panel.contains_rect(model) && panel.contains_rect(deployment),
                    "{panel:?}: {model:?} {deployment:?}"
                );
                let effort = combo(text(en, "Default", "默认强度"));
                let editor = control_rect(&frame, |n| {
                    n.label() == Some(text(en, "Message to assistant", "发送给助手的消息"))
                });
                assert!(model.top() >= editor.bottom() && effort.left() >= model.right());
                assert!(deployment.top() >= model.bottom() && panel.contains_rect(effort));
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
}
