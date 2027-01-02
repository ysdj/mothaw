//! Scheduled checks. The assistant contributes only a draft, never a task ID or action.
use super::{Api, REQUEST_TIMEOUT, Request, SemiboldText, egui, kit, lucide, successful, text};
use serde_json::{Value, json};
use shadcn_egui::components::badge::{Badge, BadgeVariant};
use std::time::Duration;
use web_time::Instant;

const REFRESH: Duration = Duration::from_secs(15);

fn cadence(n: u64, en: bool) -> String {
    if en {
        format!("Every {n} min")
    } else {
        format!("每 {n} 分钟")
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Draft {
    title: String,
    interval: u64,
    prompt: String,
    model: String,
}

impl Draft {
    pub(super) fn parse(value: &Value) -> Option<Self> {
        let draft = Self {
            title: value["title"].as_str()?.into(),
            interval: value["interval_minutes"].as_u64()?,
            model: value["model"].as_str()?.into(),
            prompt: value["prompt"].as_str()?.into(),
        };
        draft.valid().then_some(draft)
    }

    fn valid_prompt(&self) -> bool {
        !self.model.trim().is_empty() && self.prompt.len() <= 4096 && !self.prompt.trim().is_empty()
    }

    fn valid(&self) -> bool {
        !self.title.trim().is_empty()
            && self.title.len() <= 160
            && !self.title.chars().any(char::is_control)
            && (1..=10080).contains(&self.interval)
            && self.valid_prompt()
    }

    fn body(&self) -> Value {
        json!({"title":self.title.trim(),"interval_minutes":self.interval,"model":self.model,"prompt":self.prompt})
    }

    pub(super) fn bytes(&self) -> usize {
        self.title.len() + self.prompt.len()
    }

    pub(super) fn show(&self, ui: &mut egui::Ui, en: bool) -> bool {
        ui.add_space(6.);
        kit::divider(ui);
        ui.add(egui::Label::new(egui::RichText::new(&self.title).semibold()).wrap());
        kit::hint(
            ui,
            &format!(
                "{}  {}",
                text(en, "Task draft", "任务草稿"),
                cadence(self.interval, en)
            ),
        );
        kit::Button::secondary(text(en, "Review prompt", "查看并编辑提示词"))
            .icon(&lucide::CALENDAR_CLOCK)
            .show(ui)
            .clicked()
    }
}

#[derive(Clone, PartialEq)]
struct Key {
    id: String,
    revision: u64,
}

impl Key {
    fn attach(&self, body: &mut Value) {
        body["id"] = json!(self.id);
        body["revision"] = json!(self.revision);
    }
}

enum TaskKind {
    Prompt(Draft),
    Host {
        title: String,
        interval: u64,
        source: String,
        running: bool,
        queued: bool,
    },
    RemoteHost {
        title: String,
        interval: u64,
        source: String,
        running: bool,
        queued: bool,
        stale: bool,
    },
    SharedPrompt {
        draft: Draft,
        source: String,
        devices: Vec<Device>,
    },
}

struct Device {
    source: String,
    enabled: bool,
    stale: bool,
    next: Option<i64>,
    last: Option<i64>,
}

impl Device {
    fn parse(value: &Value) -> Option<Self> {
        Some(Self {
            source: value["source"].as_str()?.into(),
            enabled: value["enabled"].as_bool()?,
            stale: value["stale"] == true,
            next: value["next_run_at"].as_i64(),
            last: value["last_run_at"].as_i64(),
        })
    }
}

fn status(enabled: bool, en: bool) -> &'static str {
    if enabled {
        text(en, "Enabled", "已启用")
    } else {
        text(en, "Paused", "已暂停")
    }
}

fn run_times(ui: &mut egui::Ui, en: bool, next: Option<i64>, last: Option<i64>) {
    if let Some(next) = next {
        kit::hint(
            ui,
            &format!("{}  {}", text(en, "Next run", "下次运行"), timestamp(next)),
        );
    }
    if let Some(last) = last {
        kit::hint(
            ui,
            &format!("{}  {}", text(en, "Last run", "上次运行"), timestamp(last)),
        );
    }
}

struct Task {
    key: Key,
    kind: TaskKind,
    enabled: bool,
    next: Option<i64>,
    last: Option<i64>,
    result: Option<String>,
    duplicate_enabled_instances: bool,
    enabled_instance_count: u64,
}

impl Task {
    fn parse(row: &Value) -> Option<Self> {
        Some(Self {
            key: Key {
                id: row["id"].as_str()?.into(),
                revision: row["revision"].as_u64()?,
            },
            kind: if row["kind"] == "remote_host" {
                TaskKind::RemoteHost {
                    title: row["title"].as_str()?.into(),
                    interval: row["interval_minutes"].as_u64()?,
                    source: row["source"].as_str()?.into(),
                    running: row["running"] == true,
                    queued: row["queued"] == true,
                    stale: row["stale"] == true,
                }
            } else if row["kind"] == "shared_prompt" {
                TaskKind::SharedPrompt {
                    draft: Draft::parse(row)?,
                    source: row["source"].as_str()?.into(),
                    devices: row["devices"]
                        .as_array()?
                        .iter()
                        .map(Device::parse)
                        .collect::<Option<_>>()?,
                }
            } else if row["kind"] == "host" {
                TaskKind::Host {
                    title: row["title"].as_str()?.into(),
                    interval: row["interval_minutes"].as_u64()?,
                    source: row["source"].as_str().unwrap_or("This device").into(),
                    running: row["running"] == true,
                    queued: row["queued"] == true,
                }
            } else {
                TaskKind::Prompt(Draft::parse(row)?)
            },
            enabled: row["enabled"].as_bool()?,

            next: row["next_run_at"].as_i64(),
            last: row["last_run_at"].as_i64(),
            result: row["last_result"].as_str().map(str::to_owned),
            duplicate_enabled_instances: row["duplicate_enabled_instances"] == true,
            enabled_instance_count: row["enabled_instance_count"].as_u64().unwrap_or_default(),
        })
    }

    fn summary(&self, ui: &mut egui::Ui, en: bool) {
        let interval = match &self.kind {
            TaskKind::Prompt(draft) => {
                ui.add(egui::Label::new(egui::RichText::new(&draft.title).semibold()).wrap());
                draft.interval
            }
            TaskKind::Host {
                title,
                interval,
                source,
                ..
            } => {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        Badge::new(text(en, "Managed script", "托管脚本"))
                            .variant(BadgeVariant::Secondary),
                    );
                    ui.add(egui::Label::new(egui::RichText::new(title).semibold()).wrap());
                    kit::hint(ui, &format!("{}: {source}", text(en, "Source", "来源")));
                });
                *interval
            }
            TaskKind::SharedPrompt { draft, .. } => {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        Badge::new(text(en, "Shared definition", "共享定义"))
                            .variant(BadgeVariant::Secondary),
                    );
                    ui.add(egui::Label::new(egui::RichText::new(&draft.title).semibold()).wrap());
                });
                draft.interval
            }
            TaskKind::RemoteHost {
                title, interval, ..
            } => {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        Badge::new(text(en, "Device status · Read-only", "设备执行状态 · 只读"))
                            .variant(BadgeVariant::Secondary),
                    );
                    ui.add(egui::Label::new(egui::RichText::new(title).semibold()).wrap());
                });
                *interval
            }
        };
        if let TaskKind::SharedPrompt {
            source, devices, ..
        } = &self.kind
        {
            kit::hint(ui, &cadence(interval, en));
            ui.horizontal_wrapped(|ui| {
                kit::hint(
                    ui,
                    &format!(
                        "{} ({source}) · {}",
                        text(en, "This device", "本机"),
                        status(self.enabled, en)
                    ),
                );
                if devices
                    .iter()
                    .any(|device| device.source == *source && device.stale)
                {
                    ui.add(
                        Badge::new(text(en, "Stale", "已过期")).variant(BadgeVariant::Secondary),
                    );
                }
            });
        } else {
            kit::hint(
                ui,
                &format!("{}  {}", status(self.enabled, en), cadence(interval, en)),
            );
        }
        if self.duplicate_enabled_instances {
            kit::hint(
                ui,
                &format!(
                    "{} {}",
                    text(en, "Enabled on", "已在"),
                    if en {
                        format!(
                            "{} devices; may run more than once",
                            self.enabled_instance_count
                        )
                    } else {
                        format!("{} 个客户端启用，可能重复运行", self.enabled_instance_count)
                    },
                ),
            );
        }
        if let TaskKind::RemoteHost {
            source,
            running,
            queued,
            stale,
            ..
        } = &self.kind
        {
            ui.horizontal_wrapped(|ui| {
                kit::hint(ui, &format!("{}: {source}", text(en, "Source", "来源")));
                for (active, label) in [
                    (*running, text(en, "Running", "运行中")),
                    (*queued, text(en, "Queued", "已排队")),
                    (*stale, text(en, "Stale", "已过期")),
                ] {
                    if active {
                        ui.add(Badge::new(label).variant(BadgeVariant::Secondary));
                    }
                }
            });
        }
        run_times(ui, en, self.next, self.last);
        if let Some(result) = &self.result
            && (self.last.is_some()
                || matches!(
                    self.kind,
                    TaskKind::Host { .. } | TaskKind::RemoteHost { .. }
                ))
        {
            ui.add(egui::Label::new(result).wrap().selectable(true));
        }
        if let TaskKind::SharedPrompt {
            source, devices, ..
        } = &self.kind
        {
            for device in devices.iter().filter(|device| device.source != *source) {
                ui.horizontal_wrapped(|ui| {
                    kit::hint(
                        ui,
                        &format!("{} · {}", device.source, status(device.enabled, en)),
                    );
                    if device.stale {
                        ui.add(
                            Badge::new(text(en, "Stale", "已过期"))
                                .variant(BadgeVariant::Secondary),
                        );
                    }
                    run_times(ui, en, device.next, device.last);
                });
            }
        }
    }

    fn host_controls(
        &self,
        ui: &mut egui::Ui,
        en: bool,
        available: bool,
        running: bool,
        queued: bool,
    ) -> Option<(Operation, Value)> {
        let mut body = ui
            .horizontal_wrapped(|ui| {
                let (label, icon) = if self.enabled {
                    (text(en, "Pause", "暂停"), &lucide::PAUSE)
                } else {
                    (text(en, "Resume", "恢复"), &lucide::PLAY)
                };
                let toggle = kit::Button::secondary(label)
                    .icon(icon)
                    .enabled(available)
                    .show(ui)
                    .clicked();
                let run = if running {
                    text(en, "Running", "运行中")
                } else if queued {
                    text(en, "Queued", "已排队")
                } else {
                    text(en, "Run now", "立即运行")
                };
                let run = kit::Button::secondary(run)
                    .icon(&lucide::PLAY)
                    .enabled(available && !running && !queued)
                    .show(ui)
                    .clicked();
                if toggle {
                    Some(json!({"action":"set_enabled","enabled":!self.enabled}))
                } else if run {
                    Some(json!({"action":"run_now"}))
                } else {
                    None
                }
            })
            .inner?;
        self.key.attach(&mut body);
        Some((Operation::HostAction, body))
    }
}

fn timestamp(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|time| crate::settings::format_action_timestamp(&time.to_rfc3339()))
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Revision {
    Current,
    NeedsRefresh,
    Review,
}

struct Editor {
    draft: Draft,
    original: Draft,
    key: Option<Key>,
    shared: bool,
    from_chat: bool,
    preview: Option<String>,
    fields: Vec<egui::Id>,
    confirm_discard: bool,
    revision: Revision,
}

impl Editor {
    fn new(draft: Draft, key: Option<Key>, from_chat: bool) -> Self {
        Self {
            original: draft.clone(),
            draft,
            key,
            shared: false,
            from_chat,
            preview: None,
            fields: Vec::new(),
            confirm_discard: false,
            revision: Revision::Current,
        }
    }

    fn dirty(&self) -> bool {
        self.from_chat || self.draft != self.original || self.revision != Revision::Current
    }

    fn latest<'a>(&self, rows: &'a [Task]) -> Option<(&'a Task, &'a Draft)> {
        let id = &self.key.as_ref()?.id;
        rows.iter().find_map(|task| match &task.kind {
            TaskKind::Prompt(draft) | TaskKind::SharedPrompt { draft, .. }
                if &task.key.id == id =>
            {
                Some((task, draft))
            }
            _ => None,
        })
    }

    fn review_revision(&mut self, ui: &mut egui::Ui, en: bool, rows: &[Task]) {
        if self.revision != Revision::Review {
            return;
        }
        let Some((latest, draft)) = self.latest(rows) else {
            return;
        };
        kit::divider(ui);
        ui.label(egui::RichText::new(text(en, "Current saved task", "当前保存的任务")).semibold());
        ui.add(egui::Label::new(&draft.title).wrap());
        ui.label(format!(
            "{} · {}",
            text(en, "Agent", "执行模型"),
            draft.model
        ));
        if self.shared {
            kit::hint(ui, &cadence(draft.interval, en));
        } else {
            kit::hint(
                ui,
                &format!(
                    "{}  {}",
                    status(latest.enabled, en),
                    cadence(draft.interval, en)
                ),
            );
        }
        ui.add(
            egui::Label::new(egui::RichText::new(&draft.prompt).monospace())
                .wrap()
                .selectable(true),
        );
        kit::hint(
            ui,
            text(
                en,
                "Saving your draft will replace this version.",
                "保存草稿将替换此版本。",
            ),
        );
        if kit::Button::secondary(text(en, "Reviewed, keep my draft", "已核对，保留我的草稿"))
            .show(ui)
            .clicked()
        {
            self.key = Some(latest.key.clone());
            self.original = draft.clone();
            self.revision = Revision::Current;
            self.confirm_discard = false;
        }
    }

    fn fields(&mut self, ui: &mut egui::Ui, en: bool, sharing_available: bool) -> bool {
        let mut model_changed = false;
        if self.shared {
            ui.add(
                Badge::new(text(en, "Shared definition", "共享定义"))
                    .variant(BadgeVariant::Secondary),
            );
            kit::hint(
                ui,
                if self.key.is_some() {
                    text(
                        en,
                        "Changes apply to all devices. Each device keeps its own enabled state.",
                        "修改将同步到所有设备，保留各设备的启用状态。",
                    )
                } else {
                    text(
                        en,
                        "WebDAV is enabled globally. This definition is shared; enablement applies only to this device.",
                        "WebDAV 全局开启，任务定义自动共享；是否启用只在本机决定。",
                    )
                },
            );
            if !sharing_available {
                kit::error_text(
                    ui,
                    text(en, "WebDAV sharing is unavailable.", "WebDAV 共享不可用。"),
                );
            }
        }
        let draft = &mut self.draft;
        let name = ui.label(text(en, "Task name", "任务名称"));
        let too_long = draft.title.len() > 160;
        let title = kit::text_field(
            ui,
            "task-name",
            &mut draft.title,
            ui.available_width(),
            true,
            "",
            too_long,
            false,
        )
        .labelled_by(name.id);
        let interval = ui
            .horizontal(|ui| {
                let label = ui.label(text(en, "Every", "每隔"));
                let response = ui
                    .add(egui::DragValue::new(&mut draft.interval).range(1..=10080))
                    .labelled_by(label.id);
                ui.label(text(en, "minutes", "分钟"));
                response
            })
            .inner;
        self.fields = vec![title.id, interval.id];
        if !self.shared {
            ui.label(format!(
                "{} · {}",
                text(en, "Agent", "执行模型"),
                draft.model
            ));
        } else {
            let label = ui.label(text(en, "Agent model", "执行模型"));
            let empty = draft.model.trim().is_empty();
            let model = kit::text_field(
                ui,
                "task-model",
                &mut draft.model,
                ui.available_width(),
                true,
                "",
                empty,
                false,
            )
            .labelled_by(label.id);
            self.fields.push(model.id);
            model_changed = model.changed();
        }
        let prompt_label = ui.label(text(en, "Task prompt", "任务提示词"));
        let mut prompt = ui
            .add(
                egui::TextEdit::multiline(&mut draft.prompt)
                    .id_salt("task-prompt")
                    .hint_text(text(
                        en,
                        "What should the agent do?",
                        "希望助手定时做什么？",
                    ))
                    .desired_width(ui.available_width())
                    .desired_rows(6),
            )
            .labelled_by(prompt_label.id);
        crate::form::edit_menu(ui, &mut prompt, &mut draft.prompt, false, true);
        self.fields.push(prompt.id);
        if draft.title.trim().is_empty() {
            kit::hint(
                ui,
                text(
                    en,
                    "Add a task name before saving.",
                    "保存前请填写任务名称。",
                ),
            );
        }
        if draft.prompt.trim().is_empty() {
            kit::hint(
                ui,
                text(
                    en,
                    "Add a prompt before running a preview.",
                    "试运行前请填写提示词。",
                ),
            );
        }
        if draft.prompt.len() > 4096 || draft.title.len() > 160 {
            kit::error_text(
                ui,
                text(
                    en,
                    "Maximum: 160 bytes for the name, 4,096 for the prompt.",
                    "名称最多 160 字节，提示词最多 4096 字节。",
                ),
            );
        }
        prompt.changed() || model_changed
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    List,
    Preview,
    Save,
    Pause,
    Delete,
    HostAction,
    LocalEnabled,
}

impl Operation {
    fn is_write(self) -> bool {
        !matches!(self, Self::List | Self::Preview)
    }
}

#[derive(Default)]
pub(super) struct Tasks {
    pub(super) open: bool,
    rows: Vec<Task>,
    sharing_available: bool,
    editor: Option<Editor>,
    confirming: Option<Key>,
    request: Option<(Request, Operation)>,
    refresh_at: Option<Instant>,
    error: Option<String>,
    list_error: Option<String>,
}

impl Tasks {
    #[cfg(test)]
    pub(super) fn request_id(&self) -> Option<u64> {
        self.request.as_ref().map(|(request, _)| request.id)
    }

    fn discard(&mut self, api: &mut Api) {
        if let Some((request, _)) = self.request.take() {
            api.discard_read(request.id);
        }
    }

    fn clear_editor(&mut self, ctx: &egui::Context) {
        if let Some(editor) = self.editor.take() {
            for id in editor.fields {
                super::forget_editor(ctx, id);
            }
        }
    }

    pub(super) fn clear_session(&mut self, api: &mut Api) {
        self.discard(api);
        self.clear_editor(api.context());
    }

    pub(super) fn blur(&self, ctx: &egui::Context) {
        if let Some(editor) = &self.editor {
            ctx.memory_mut(|memory| {
                for &id in &editor.fields {
                    memory.surrender_focus(id);
                }
            });
        }
    }

    fn pending(&self, op: Operation) -> bool {
        self.request.as_ref().is_some_and(|(_, kind)| *kind == op)
    }

    fn writing(&self) -> bool {
        self.request.as_ref().is_some_and(|(_, op)| op.is_write())
    }

    fn send(&mut self, api: &mut Api, op: Operation, body: Value) {
        if self.writing() || !super::Chatbox::authorized(api) {
            return;
        }
        self.discard(api);
        if op != Operation::List {
            self.error = None;
        }
        self.request = Some((Request::send(api, "tasks", body), op));
    }

    pub(super) fn open_list(&mut self, api: &mut Api) {
        self.open = true;
        self.confirming = None;
        self.refresh(api);
    }

    fn refresh(&mut self, api: &mut Api) {
        if self.request.is_none() {
            if let Some(editor) = &mut self.editor {
                if editor.revision != Revision::Current {
                    editor.revision = Revision::NeedsRefresh;
                }
            }
            self.send(api, Operation::List, json!({"action":"list"}));
        }
    }

    pub(super) fn review(&mut self, api: &mut Api, draft: Draft) {
        self.open = true;
        self.error = None;
        self.editor = Some(Editor::new(draft, None, true));
        self.editor.as_mut().unwrap().shared = self.sharing_available;
        self.confirming = None;
        self.refresh(api);
    }

    pub(super) fn poll(&mut self, api: &mut Api, visible: bool) {
        if let Some((request, op)) = self.request.take() {
            let reply = if let Some(reply) = api.take(request.id) {
                reply
            } else if request.sent.elapsed()
                >= if op == Operation::Preview {
                    super::TURN_TIMEOUT
                } else {
                    REQUEST_TIMEOUT
                }
            {
                api.discard_read(request.id);
                Err(text(
                    api.english(),
                    "Request timed out. Refresh to check the task list.",
                    "请求超时，请刷新任务列表核实结果。",
                )
                .into())
            } else {
                self.request = Some((request, op));
                api.context()
                    .request_repaint_after(Duration::from_millis(100));
                return;
            };
            let conflict = op.is_write()
                && reply.as_ref().is_ok_and(|value| {
                    value["ok"] == false && value["error"]["code"] == "task_revision_conflict"
                });
            let outcome = successful(reply).and_then(|value| self.accept(api, op, &value));
            if op == Operation::List {
                self.list_error = outcome.err();
                self.refresh_at = Some(Instant::now() + REFRESH);
            } else {
                if outcome.is_ok() && op.is_write() {
                    self.list_error = None;
                    self.refresh_at = Some(Instant::now() + REFRESH);
                }
                self.error = outcome.err();
            }
            if conflict {
                if let Some(editor) = self.editor.as_mut().filter(|editor| editor.key.is_some()) {
                    editor.revision = Revision::NeedsRefresh;
                }
                self.refresh(api);
            }
        }
        let needs_list = self.editor.is_none()
            || self.list_error.is_some()
            || self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.revision == Revision::NeedsRefresh);
        if visible && self.open && needs_list && self.request.is_none() {
            let delay = self
                .refresh_at
                .unwrap_or_else(Instant::now)
                .saturating_duration_since(Instant::now());
            if delay.is_zero() {
                self.refresh(api);
            }
            api.context().request_repaint_after(delay);
        }
    }

    fn accept(&mut self, api: &Api, op: Operation, value: &Value) -> Result<(), String> {
        let invalid = || {
            text(
                api.english(),
                "Invalid task response. Refresh to check.",
                "任务响应无效，请刷新核实。",
            )
            .to_owned()
        };
        if op == Operation::Preview {
            let result = value["result"].as_str().ok_or_else(invalid)?;
            self.editor.as_mut().ok_or_else(invalid)?.preview = Some(result.into());
        } else {
            self.rows = value["tasks"]
                .as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(Task::parse)
                .collect::<Option<_>>()
                .ok_or_else(invalid)?;
            self.sharing_available = value["sharing_available"] == true;
            if let Some(editor) = &mut self.editor
                && editor.key.is_none()
            {
                editor.shared = self.sharing_available;
            }
            if op == Operation::Save {
                self.clear_editor(api.context());
            } else if let Some(editor) = &mut self.editor {
                if editor.revision != Revision::Current {
                    editor.revision = Revision::Review;
                }
            }
            if self
                .confirming
                .as_ref()
                .is_some_and(|key| !self.rows.iter().any(|row| &row.key == key))
            {
                self.confirming = None;
            }
        }
        Ok(())
    }

    fn leave_editor(&mut self, api: &mut Api) {
        self.open = self.editor.as_ref().is_some_and(|editor| !editor.from_chat);
        if self.pending(Operation::Preview) {
            self.discard(api);
        }
        self.clear_editor(api.context());
        self.confirming = None;
        if self.open {
            self.refresh(api);
        }
    }

    /// The only navigation that fills the chat composer is an explicit request for a draft.
    pub(super) fn show(&mut self, ui: &mut egui::Ui, api: &mut Api, model: &str) -> bool {
        let en = api.english();
        let editing = self.editor.is_some();
        let mut back = false;
        ui.horizontal(|ui| {
            let to_list = self.editor.as_ref().is_some_and(|editor| !editor.from_chat);
            let name = if to_list {
                text(en, "Back to tasks", "返回任务")
            } else {
                text(en, "Back to chat", "返回对话")
            };
            back = kit::tool_button(
                ui,
                &lucide::ARROW_LEFT,
                name,
                !self.pending(Operation::Save),
            )
            .clicked();
            let title = if editing {
                text(en, "Edit task", "编辑任务")
            } else {
                text(en, "Scheduled tasks", "定时任务")
            };
            ui.label(egui::RichText::new(title).size(kit::TITLE_SIZE).semibold());
            let refreshable = !editing
                || self.list_error.is_some()
                || self
                    .editor
                    .as_ref()
                    .is_some_and(|editor| editor.revision != Revision::Current);
            if refreshable {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if kit::busy_tool_button(
                        ui,
                        &lucide::REFRESH_CW,
                        text(en, "Refresh tasks", "刷新任务"),
                        self.request.is_none(),
                        self.pending(Operation::List),
                    )
                    .clicked()
                    {
                        if self.sharing_available {
                            self.send(api, Operation::List, json!({"action":"refresh_shared"}));
                        } else {
                            self.refresh(api);
                        }
                    }
                });
            }
        });
        if back {
            if let Some(editor) = self.editor.as_mut().filter(|editor| editor.dirty()) {
                editor.confirm_discard = true;
            } else {
                self.leave_editor(api);
                return false;
            }
        }
        ui.add_space(4.);
        kit::divider(ui);
        ui.add_space(6.);
        // Keep request failures outside the scrolling prompt/list surface.
        for error in [&self.error, &self.list_error].into_iter().flatten() {
            kit::error_text(ui, error);
        }
        if let Some(editor) = &self.editor {
            if editor.revision != Revision::Current {
                kit::hint(
                    ui,
                    if editor.revision == Revision::Review && editor.latest(&self.rows).is_none() {
                        text(
                            en,
                            "This task was deleted. Your draft is retained.",
                            "此任务已删除，草稿仍保留。",
                        )
                    } else {
                        text(
                            en,
                            "Review the current saved task below before saving again.",
                            "再次保存前，请核对下方当前保存的任务。",
                        )
                    },
                );
            }
        }
        let mut discard = false;
        if let Some(editor) = self.editor.as_mut().filter(|editor| editor.confirm_discard) {
            ui.label(text(en, "Discard unsaved changes?", "放弃未保存的更改？"));
            ui.horizontal_wrapped(|ui| {
                if kit::Button::secondary(text(en, "Keep editing", "继续编辑"))
                    .show(ui)
                    .clicked()
                {
                    editor.confirm_discard = false;
                }
                discard = kit::Button::destructive(text(en, "Discard changes", "放弃更改"))
                    .show(ui)
                    .clicked();
            });
        }
        if discard {
            self.leave_editor(api);
            return false;
        }
        crate::scroll::PersistentVertical::new()
            .id_salt(("task-view", editing))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_max_width(
                    (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                );
                if editing {
                    self.edit(ui, api);
                    false
                } else {
                    self.list(ui, api, model)
                }
            })
            .inner
    }

    fn edit(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        let saving = self.pending(Operation::Save);
        let discarding = self.editor.as_ref().unwrap().confirm_discard;
        if self.editor.as_ref().unwrap().revision != Revision::Current {
            self.editor
                .as_mut()
                .unwrap()
                .review_revision(ui, en, &self.rows);
            ui.add_space(8.);
        }
        let preview_input_changed = ui
            .add_enabled_ui(!saving && !discarding, |ui| {
                self.editor
                    .as_mut()
                    .unwrap()
                    .fields(ui, en, self.sharing_available)
            })
            .inner;
        if preview_input_changed {
            if self.pending(Operation::Preview) {
                self.discard(api);
            }
            self.editor.as_mut().unwrap().preview = None;
        }
        let editor = self.editor.as_ref().unwrap();
        let idle = self.request.is_none() && !discarding;
        let shared = editor.shared;
        let can_save = (idle || (!discarding && !shared && self.pending(Operation::List)))
            && editor.draft.valid()
            && editor.revision == Revision::Current
            && (!shared || self.sharing_available);
        let mut save = None;
        ui.add_space(4.);
        let preview = kit::Button::secondary(text(en, "Run preview", "试运行"))
            .icon(&lucide::PLAY)
            .enabled(idle && editor.draft.valid_prompt())
            .busy(self.pending(Operation::Preview))
            .show(ui)
            .clicked();
        if let Some(result) = &editor.preview {
            kit::surface(ui, shadcn_egui::style::Rung::Sm, |ui| {
                egui::Frame::NONE.inner_margin(10.).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(text(en, "Preview result", "试运行结果")).semibold(),
                    );
                    super::files::markdown(ui, result);
                });
            });
        }
        ui.add_space(8.);
        ui.horizontal_wrapped(|ui| {
            if shared && editor.key.is_some() {
                if kit::Button::primary(text(en, "Save shared definition", "保存共享定义"))
                    .enabled(can_save)
                    .show(ui)
                    .clicked()
                {
                    save = Some(json!({"action":"save_shared","draft":editor.draft.body()}));
                }
                return;
            }
            let action = if shared { "save_shared" } else { "save" };
            if kit::Button::secondary(text(en, "Save paused", "保存并暂停"))
                .enabled(can_save)
                .show(ui)
                .clicked()
            {
                save = Some(json!({"action":action,"draft":editor.draft.body(),"enabled":false}));
            }
            let enable = kit::Button::primary(if shared {
                text(en, "Save and enable on this device", "保存并在本机启用")
            } else {
                text(en, "Save and enable", "保存并启用")
            })
            .enabled(can_save)
            .show(ui);
            if enable.clicked() {
                save = Some(json!({"action":action,"draft":editor.draft.body(),"enabled":true}));
            }
        });
        if preview {
            let body = json!({"action":"preview","draft":editor.draft.body()});
            self.editor.as_mut().unwrap().preview = None;
            self.send(api, Operation::Preview, body);
        } else if let Some(mut body) = save {
            if let Some(key) = &editor.key {
                key.attach(&mut body);
            }
            self.send(api, Operation::Save, body);
        }
    }

    fn list(&mut self, ui: &mut egui::Ui, api: &mut Api, model: &str) -> bool {
        let en = api.english();
        let available = !self.writing();
        let ask = ui
            .horizontal_wrapped(|ui| {
                let ask = kit::Button::primary(text(en, "Ask assistant", "让助手起草"))
                    .icon(&lucide::MESSAGE_SQUARE_TEXT)
                    .show(ui)
                    .clicked();
                if kit::Button::secondary(text(en, "New task", "新建任务"))
                    .icon(&lucide::SQUARE_PEN)
                    .enabled(available)
                    .show(ui)
                    .clicked()
                {
                    let draft = Draft {
                        title: String::new(),
                        interval: 60,
                        prompt: String::new(),
                        model: model.into(),
                    };
                    let mut editor = Editor::new(draft, None, false);
                    editor.shared = self.sharing_available;
                    self.editor = Some(editor);
                }
                ask
            })
            .inner;
        if ask {
            self.open = false;
            self.confirming = None;
            return true;
        }
        ui.add_space(10.);
        if self.rows.is_empty() && self.error.is_none() && self.list_error.is_none() {
            kit::hint(
                ui,
                if self.pending(Operation::List) {
                    text(en, "Loading tasks…", "正在读取任务…")
                } else {
                    text(en, "No scheduled tasks", "暂无定时任务")
                },
            );
        }
        let mut action = None;
        for row in &self.rows {
            ui.push_id(&row.key.id, |ui| {
                kit::divider(ui);
                row.summary(ui, en);
                let (draft, shared) = match &row.kind {
                    TaskKind::Prompt(draft) => (draft, false),
                    TaskKind::SharedPrompt { draft, .. } => (draft, true),
                    TaskKind::RemoteHost { .. } => return,
                    TaskKind::Host {
                        running, queued, ..
                    } => {
                        if let Some(host_action) =
                            row.host_controls(ui, en, available, *running, *queued)
                        {
                            action = Some(host_action);
                        }
                        return;
                    }
                };
                let delete_label = if shared {
                    text(en, "Delete from all devices", "从所有设备删除")
                } else {
                    text(en, "Delete task", "删除任务")
                };
                if self.confirming.as_ref() == Some(&row.key) {
                    ui.label(if shared {
                        text(
                            en,
                            "Delete this shared definition from all devices?",
                            "从所有设备删除此共享定义？",
                        )
                    } else {
                        text(en, "Delete this task?", "删除此任务？")
                    });
                    ui.horizontal_wrapped(|ui| {
                        if kit::Button::secondary(text(en, "Cancel", "取消"))
                            .show(ui)
                            .clicked()
                        {
                            self.confirming = None;
                        }
                        if kit::Button::destructive(delete_label)
                            .enabled(available)
                            .show(ui)
                            .clicked()
                        {
                            let mut body =
                                json!({"action":if shared { "delete_shared" } else { "delete" }});
                            row.key.attach(&mut body);
                            action = Some((Operation::Delete, body));
                        }
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        if kit::tool_button(
                            ui,
                            &lucide::SQUARE_PEN,
                            if shared {
                                text(en, "Edit shared definition", "编辑共享定义")
                            } else {
                                text(en, "Edit task", "编辑任务")
                            },
                            available,
                        )
                        .clicked()
                        {
                            let mut editor =
                                Editor::new(draft.clone(), Some(row.key.clone()), false);
                            editor.shared = shared;
                            self.editor = Some(editor);
                        }
                        if shared {
                            let (label, icon) = if row.enabled {
                                (
                                    text(en, "Pause on this device", "仅在本机暂停"),
                                    &lucide::PAUSE,
                                )
                            } else {
                                (
                                    text(en, "Enable on this device", "仅在本机启用"),
                                    &lucide::PLAY,
                                )
                            };
                            if kit::Button::secondary(label)
                                .icon(icon)
                                .enabled(available)
                                .show(ui)
                                .clicked()
                            {
                                let mut body =
                                    json!({"action":"set_local_enabled","enabled":!row.enabled});
                                row.key.attach(&mut body);
                                action = Some((Operation::LocalEnabled, body));
                            }
                        } else if row.enabled {
                            if kit::tool_button(
                                ui,
                                &lucide::PAUSE,
                                text(en, "Pause task", "暂停任务"),
                                available,
                            )
                            .clicked()
                            {
                                let mut body =
                                    json!({"action":"save","draft":draft.body(),"enabled":false});
                                row.key.attach(&mut body);
                                action = Some((Operation::Pause, body));
                            }
                        } else if kit::tool_button(
                            ui,
                            &lucide::PLAY,
                            text(en, "Review and enable", "预览并启用"),
                            available,
                        )
                        .clicked()
                        {
                            let mut editor =
                                Editor::new(draft.clone(), Some(row.key.clone()), false);
                            editor.shared = shared;
                            self.editor = Some(editor);
                        }
                        if kit::tool_button(ui, &lucide::TRASH_2, delete_label, available).clicked()
                        {
                            self.confirming = Some(row.key.clone());
                        }
                    });
                }
            });
            ui.add_space(6.);
        }
        if self.editor.is_some() {
            self.confirming = None;
        }
        if let Some((op, body)) = action {
            self.confirming = None;
            self.send(api, op, body);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_frame, click_at, click_label, control_rect, fixture};
    use super::*;

    fn draft() -> Draft {
        Draft {
            title: "Local check".into(),
            interval: 60,
            model: "Exact-Model[1m]".into(),
            prompt: "model_count".into(),
        }
    }

    fn row(revision: u64) -> Value {
        json!({"id":"task-a","revision":revision,"title":"Local check",
            "interval_minutes":60,"model":"Exact-Model[1m]","prompt":"model_count","enabled":true})
    }

    fn reply(chat: &mut super::super::Chatbox, api: &mut Api, value: Result<Value, String>) {
        let id = chat.tasks.request_id().expect("pending task request");
        api.insert_test_reply(id, value);
        chat.tasks.poll(api, false);
    }

    fn load(chat: &mut super::super::Chatbox, api: &mut Api) {
        api.context().enable_accesskit();
        chat.tasks.open_list(api);
        reply(chat, api, Ok(json!({"ok":true,"tasks":[row(1)]})));
    }

    fn mixed(revision: u64, enabled: bool) -> Value {
        json!({"ok":true,"tasks":[row(1), {
            "kind":"host","id":"host-a","revision":revision,"title":"Local backup",
            "interval_minutes":30,"enabled":enabled,"next_run_at":enabled.then_some(3600),
            "last_run_at":1800,"last_result":"Backup succeeded"
        }]})
    }

    fn remote_row(enabled: bool, running: bool, queued: bool, stale: bool) -> Value {
        json!({
            "kind":"remote_host","id":"remote:host:lv:backup","revision":4,"source":"LV",
            "title":"Remote backup","interval_minutes":45,"enabled":enabled,
            "next_run_at":enabled.then_some(4500),"last_run_at":2700,
            "last_result":"Remote backup succeeded","running":running,"queued":queued,"stale":stale
        })
    }

    const SHARED_ID: &str = "shared:7cbcff8b-62f0-45cc-804f-b5ac76ecaf52";

    fn shared_list(revision: u64, enabled: bool) -> Value {
        json!({"ok":true,"sharing_available":true,"tasks":[{
            "kind":"shared_prompt","id":SHARED_ID,"revision":revision,"source":"Desk",
            "title":"Local check","interval_minutes":60,"model":"Exact-Model[1m]","prompt":"model_count",
            "enabled":enabled,"next_run_at":enabled.then_some(3600),"last_run_at":1800,"last_result":"Check succeeded",
            "enabled_instance_count":if enabled {2} else {1},"duplicate_enabled_instances":enabled,
            "devices":[
                {"source":"Laptop","enabled":true,"stale":true,"next_run_at":7200,"last_run_at":2700},
                {"source":"Desk","enabled":enabled,"stale":false,"next_run_at":enabled.then_some(3600),"last_run_at":1800}
            ]
        }]})
    }

    fn shared_fixture() -> (super::super::Chatbox, Api) {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open_list(&mut api);
        reply(&mut chat, &mut api, Ok(shared_list(7, true)));
        (chat, api)
    }

    fn assert_request(chat: &super::super::Chatbox, api: &Api, expected: Value) {
        let id = chat.tasks.request_id().expect("pending task request");
        assert!(api.recorded_test_request(id) == Some(("/host/chat/tasks", &expected)));
    }

    #[test]
    fn shared_definition_has_one_editor_and_model_changes_invalidate_preview() {
        let (mut chat, mut api) = shared_fixture();
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        assert_eq!(
            nodes
                .iter()
                .filter(|(_, n)| n.role() == egui::accesskit::Role::Button
                    && n.label() == Some("Edit shared definition"))
                .count(),
            1
        );
        for label in [
            "Shared definition",
            "This device (Desk) · Enabled",
            "Laptop · Enabled",
            "Stale",
            "Check succeeded",
            "Enabled on 2 devices; may run more than once",
            &format!("Next run  {}", timestamp(3600)),
            &format!("Last run  {}", timestamp(2700)),
        ] {
            assert!(
                nodes
                    .iter()
                    .any(|(_, n)| n.label() == Some(label) || n.value() == Some(label)),
                "{label}"
            );
        }
        click_label(&mut chat, &mut api, "Edit shared definition");
        chat.tasks.editor.as_mut().unwrap().preview = Some("old".into());
        chat_frame(&mut chat, &mut api, vec![]);
        let [_, _, model, _] = chat.tasks.editor.as_ref().unwrap().fields.as_slice() else {
            panic!("expected name, interval, model and prompt fields");
        };
        let rect = api.context().read_response(*model).unwrap().rect;
        chat_frame(&mut chat, &mut api, click_at(rect.center()));
        chat_frame(&mut chat, &mut api, vec![egui::Event::Text("X".into())]);
        let editor = chat.tasks.editor.as_ref().unwrap();
        assert!(editor.preview.is_none());
        assert_ne!(editor.draft.model, draft().model);
        let edited = editor.draft.body();
        click_label(&mut chat, &mut api, "Save shared definition");
        assert_request(
            &chat,
            &api,
            json!({"action":"save_shared","id":SHARED_ID,"revision":7,"draft":edited}),
        );
        reply(&mut chat, &mut api, Ok(shared_list(8, true)));
        assert!(chat.tasks.editor.is_none());
    }

    #[test]
    fn shared_conflict_reviews_current_model_before_retrying_definition_only() {
        let (mut chat, mut api) = shared_fixture();
        click_label(&mut chat, &mut api, "Edit shared definition");
        let mut mine = draft();
        mine.model = "Mine[1m]".into();
        chat.tasks.editor.as_mut().unwrap().draft = mine.clone();
        click_label(&mut chat, &mut api, "Save shared definition");
        reply(
            &mut chat,
            &mut api,
            Ok(
                json!({"ok":false,"error":{"code":"task_revision_conflict","message":"Changed","retryable":false}}),
            ),
        );
        assert_request(&chat, &api, json!({"action":"list"}));
        let mut latest = shared_list(12, false);
        latest["tasks"][0]["model"] = json!("Saved[1m]");
        reply(&mut chat, &mut api, Ok(latest));
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        assert!(
            nodes
                .iter()
                .any(|(_, n)| n.value() == Some("Agent · Saved[1m]")
                    || n.label() == Some("Agent · Saved[1m]"))
        );
        assert!(
            nodes
                .iter()
                .any(|(_, n)| n.label() == Some("Save shared definition") && n.is_disabled())
        );
        click_label(&mut chat, &mut api, "Reviewed, keep my draft");
        click_label(&mut chat, &mut api, "Save shared definition");
        assert_request(
            &chat,
            &api,
            json!({"action":"save_shared","id":SHARED_ID,"revision":12,"draft":mine.body()}),
        );
    }

    #[test]
    fn shared_enablement_is_local_and_never_sends_a_draft() {
        let (mut chat, mut api) = shared_fixture();
        for (label, enabled) in [
            ("Pause on this device", false),
            ("Enable on this device", true),
        ] {
            click_label(&mut chat, &mut api, label);
            assert_request(
                &chat,
                &api,
                json!({"action":"set_local_enabled","id":SHARED_ID,"revision":7,"enabled":enabled}),
            );
            reply(&mut chat, &mut api, Ok(shared_list(7, enabled)));
            assert!(chat.tasks.editor.is_none());
            assert_eq!(chat.tasks.rows[0].enabled, enabled);
        }
    }

    #[test]
    fn shared_deletion_requires_all_device_confirmation() {
        let (mut chat, mut api) = shared_fixture();
        click_label(&mut chat, &mut api, "Delete from all devices");
        assert!(chat.tasks.request.is_none());
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let question = Some("Delete this shared definition from all devices?");
        control_rect(&out, |node| {
            node.label() == question || node.value() == question
        });
        click_label(&mut chat, &mut api, "Cancel");
        assert!(chat.tasks.request.is_none() && chat.tasks.confirming.is_none());
        click_label(&mut chat, &mut api, "Delete from all devices");
        click_label(&mut chat, &mut api, "Delete from all devices");
        assert_request(
            &chat,
            &api,
            json!({"action":"delete_shared","id":SHARED_ID,"revision":7}),
        );
        reply(
            &mut chat,
            &mut api,
            Ok(json!({"ok":true,"sharing_available":false,"tasks":[]})),
        );
        assert!(chat.tasks.rows.is_empty() && !chat.tasks.sharing_available);
    }

    #[test]
    fn webdav_global_setting_makes_new_tasks_shared_with_local_enablement() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open_list(&mut api);
        click_label(&mut chat, &mut api, "New task");
        chat.tasks.editor.as_mut().unwrap().draft = draft();
        reply(
            &mut chat,
            &mut api,
            Ok(json!({"ok":true,"sharing_available":true,"tasks":[]})),
        );
        let out = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            !out.platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("Share via WebDAV"))
        );
        assert!(chat.tasks.editor.as_ref().unwrap().shared);
        click_label(&mut chat, &mut api, "Save paused");
        assert_request(
            &chat,
            &api,
            json!({"action":"save_shared","draft":draft().body(),"enabled":false}),
        );
    }

    #[test]
    fn pending_availability_check_does_not_block_a_private_save() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.review(&mut api, draft());
        assert!(chat.tasks.pending(Operation::List));
        click_label(&mut chat, &mut api, "Save and enable");
        assert_request(
            &chat,
            &api,
            json!({"action":"save","draft":draft().body(),"enabled":true}),
        );
    }

    #[test]
    fn chat_draft_is_shared_when_webdav_is_global_and_enables_only_here() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.review(&mut api, draft());
        reply(
            &mut chat,
            &mut api,
            Ok(json!({"ok":true,"sharing_available":true,"tasks":[]})),
        );
        assert!(chat.tasks.editor.as_ref().unwrap().shared);
        click_label(&mut chat, &mut api, "Save and enable on this device");
        assert_request(
            &chat,
            &api,
            json!({"action":"save_shared","draft":draft().body(),"enabled":true}),
        );
    }

    #[test]
    fn webdav_global_edit_scope_has_no_per_task_toggle() {
        let (mut chat, mut api) = shared_fixture();
        click_label(&mut chat, &mut api, "Edit shared definition");
        let out = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            !out.platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("Share via WebDAV"))
        );
        assert!(chat.tasks.editor.as_ref().unwrap().shared);
    }

    #[test]
    fn mixed_tasks_show_managed_schedule_and_keep_prompt_controls() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open_list(&mut api);
        let mut response = mixed(7, true);
        response["tasks"]
            .as_array_mut()
            .unwrap()
            .push(remote_row(true, false, false, false));
        reply(&mut chat, &mut api, Ok(response));
        assert_eq!(chat.tasks.rows.len(), 3);
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        for label in [
            "Local check",
            "Managed script",
            "Local backup",
            "Enabled  Every 30 min",
            &format!("Next run  {}", timestamp(3600)),
            &format!("Last run  {}", timestamp(1800)),
            "Backup succeeded",
            "Remote backup",
            "Device status · Read-only",
            "Source: LV",
            "Enabled  Every 45 min",
            &format!("Next run  {}", timestamp(4500)),
            &format!("Last run  {}", timestamp(2700)),
            "Remote backup succeeded",
        ] {
            assert!(
                nodes
                    .iter()
                    .any(|(_, n)| n.label() == Some(label) || n.value() == Some(label)),
                "{label}"
            );
        }
        for (label, count) in [
            ("Edit task", 1),
            ("Delete task", 1),
            ("Run now", 1),
            ("Run preview", 0),
        ] {
            assert_eq!(
                nodes
                    .iter()
                    .filter(|(_, n)| n.role() == egui::accesskit::Role::Button
                        && n.label() == Some(label))
                    .count(),
                count,
                "{label}"
            );
        }
        click_label(&mut chat, &mut api, "Edit task");
        assert!(chat.tasks.editor.as_ref().unwrap().draft == draft());
    }

    #[test]
    fn commandless_remote_hosts_show_status_without_action_buttons() {
        for (running, queued, stale) in [
            (false, false, false),
            (false, true, false),
            (true, false, true),
        ] {
            let (mut chat, mut api) = fixture();
            api.context().enable_accesskit();
            chat.tasks.open_list(&mut api);
            let mut row = remote_row(running || queued, running, queued, stale);
            row["last_run_at"] = Value::Null;
            reply(&mut chat, &mut api, Ok(json!({"ok":true,"tasks":[row]})));
            assert!(chat.tasks.list_error.is_none());
            let out = chat_frame(&mut chat, &mut api, vec![]);
            let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
            for (label, expected) in [
                ("Running", running),
                ("Queued", queued),
                ("Stale", stale),
                ("Paused  Every 45 min", !running && !queued),
                ("Remote backup succeeded", true),
            ] {
                assert_eq!(
                    nodes
                        .iter()
                        .any(|(_, n)| n.label() == Some(label) || n.value() == Some(label)),
                    expected,
                    "{label}"
                );
            }
            for label in [
                "Pause task",
                "Pause",
                "Resume",
                "Run now",
                "Edit task",
                "Review and enable",
                "Delete task",
            ] {
                assert!(
                    !nodes.iter().any(|(_, node)| {
                        node.role() == egui::accesskit::Role::Button && node.label() == Some(label)
                    }),
                    "unexpected remote action: {label}"
                );
            }
        }
    }

    #[test]
    fn host_controls_send_only_revisioned_actions_and_accept_full_replies() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open_list(&mut api);
        reply(&mut chat, &mut api, Ok(mixed(7, true)));
        let mut queued = mixed(9, true);
        queued["tasks"][1]["queued"] = json!(true);
        for (label, body, response) in [
            (
                "Pause",
                json!({"action":"set_enabled","id":"host-a","revision":7,"enabled":false}),
                mixed(8, false),
            ),
            (
                "Resume",
                json!({"action":"set_enabled","id":"host-a","revision":8,"enabled":true}),
                mixed(9, true),
            ),
            (
                "Run now",
                json!({"action":"run_now","id":"host-a","revision":9}),
                queued,
            ),
        ] {
            chat.tasks.refresh(&mut api);
            assert!(chat.tasks.pending(Operation::List));
            click_label(&mut chat, &mut api, label);
            let id = chat.tasks.request_id().unwrap();
            assert_eq!(
                api.recorded_test_request(id),
                Some(("/host/chat/tasks", &body))
            );
            assert!(chat.tasks.writing());
            reply(&mut chat, &mut api, Ok(response));
            assert!(chat.tasks.request_id().is_none() && chat.tasks.editor.is_none());
            assert!(chat.tasks.error.is_none());
        }
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        for (label, disabled) in [("Queued", true), ("Pause", false), ("Edit task", false)] {
            assert!(
                nodes
                    .iter()
                    .any(|(_, n)| n.label() == Some(label) && n.is_disabled() == disabled),
                "{label}"
            );
        }
    }

    #[test]
    fn back_keeps_edited_drafts_until_discard_is_confirmed() {
        for from_chat in [false, true] {
            let (mut chat, mut api) = fixture();
            api.context().enable_accesskit();
            chat.tasks.open = true;
            let mut editor = Editor::new(draft(), None, from_chat);
            editor.draft.title = "Unsaved name".into();
            editor.draft.interval = 17;
            editor.draft.prompt = "route_count".into();
            let edited = editor.draft.clone();
            chat.tasks.editor = Some(editor);
            click_label(
                &mut chat,
                &mut api,
                if from_chat {
                    "Back to chat"
                } else {
                    "Back to tasks"
                },
            );
            assert!(
                chat.tasks.open && chat.tasks.editor.is_some(),
                "Back retains unsaved edits"
            );
            assert!(chat.tasks.editor.as_ref().unwrap().draft == edited);
            click_label(&mut chat, &mut api, "Keep editing");
            assert!(chat.tasks.editor.as_ref().unwrap().draft == edited);
            click_label(
                &mut chat,
                &mut api,
                if from_chat {
                    "Back to chat"
                } else {
                    "Back to tasks"
                },
            );
            click_label(&mut chat, &mut api, "Discard changes");
            assert!(chat.tasks.editor.is_none());
            assert_eq!(chat.tasks.open, !from_chat);
        }
    }

    #[test]
    fn list_refresh_retains_failed_action_error() {
        let (mut chat, mut api) = fixture();
        load(&mut chat, &mut api);
        click_label(&mut chat, &mut api, "Pause task");
        reply(
            &mut chat,
            &mut api,
            Err("Task storage is unavailable.".into()),
        );
        click_label(&mut chat, &mut api, "Refresh tasks");
        reply(&mut chat, &mut api, Ok(json!({"ok":true,"tasks":[row(1)]})));
        let out = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(
                    |(_, node)| node.value() == Some("Task storage is unavailable.")
                        || node.label() == Some("Task storage is unavailable.")
                ),
            "background read success retains the write failure"
        );
    }

    #[test]
    fn deleted_conflict_keeps_editor_and_never_creates_a_replacement() {
        let (mut chat, mut api) = fixture();
        load(&mut chat, &mut api);
        click_label(&mut chat, &mut api, "Edit task");
        chat.tasks.editor.as_mut().unwrap().draft.prompt = "route_count".into();
        click_label(&mut chat, &mut api, "Save paused");
        reply(
            &mut chat,
            &mut api,
            Ok(json!({"ok":false,"error":{
                "code":"task_revision_conflict","message":"Changed","retryable":false
            }})),
        );
        reply(&mut chat, &mut api, Ok(json!({"ok":true,"tasks":[]})));
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let enabled = |label| {
            out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .is_some_and(|(_, node)| !node.is_disabled())
        };
        assert!(chat.tasks.editor.is_some());
        assert_eq!(
            chat.tasks.editor.as_ref().unwrap().draft.prompt,
            "route_count"
        );
        assert!(!enabled("Save paused") && !enabled("Save and enable"));
        assert!(
            !out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Reviewed, keep my draft"))
        );
        assert!(chat.tasks.error.is_some());
        assert!(
            chat.tasks.request_id().is_none(),
            "no implicit create is sent"
        );
    }

    #[test]
    fn list_errors_retry_and_clear_after_success() {
        let (mut chat, mut api) = fixture();
        chat.tasks.open = true;
        chat.tasks.list_error = Some("offline".into());
        chat.tasks.refresh_at = Some(Instant::now() - REFRESH);
        chat.tasks.poll(&mut api, true);
        let first = chat.tasks.request_id().unwrap();
        assert_eq!(
            api.recorded_test_request(first),
            Some(("/host/chat/tasks", &json!({"action":"list"})))
        );
        reply(&mut chat, &mut api, Err("still offline".into()));
        assert_eq!(chat.tasks.list_error.as_deref(), Some("still offline"));
        let delay = chat
            .tasks
            .refresh_at
            .unwrap()
            .saturating_duration_since(Instant::now());
        assert!(delay <= REFRESH && delay > Duration::from_secs(14));
        chat.tasks.refresh_at = Some(Instant::now() - Duration::from_secs(1));
        chat.tasks.poll(&mut api, true);
        assert!(
            chat.tasks.pending(Operation::List),
            "failed list schedules another retry"
        );
        reply(&mut chat, &mut api, Ok(json!({"ok":true,"tasks":[]})));
        assert!(chat.tasks.list_error.is_none());
    }

    #[test]
    fn pause_and_delete_conflicts_refresh_without_hidden_recreation() {
        for op in [Operation::Pause, Operation::Delete] {
            let (mut chat, mut api) = fixture();
            load(&mut chat, &mut api);
            if op == Operation::Pause {
                chat.tasks.send(
                    &mut api,
                    Operation::Pause,
                    json!({"action":"save","draft":draft().body(),"enabled":false,"id":"task-a","revision":1}),
                );
            } else {
                chat.tasks.send(
                    &mut api,
                    Operation::Delete,
                    json!({"action":"delete","id":"task-a","revision":1}),
                );
            }
            reply(
                &mut chat,
                &mut api,
                Ok(
                    json!({"ok":false,"error":{"code":"task_revision_conflict","message":"Changed","retryable":false}}),
                ),
            );
            let list = chat.tasks.request_id().unwrap();
            assert_eq!(
                api.recorded_test_request(list),
                Some(("/host/chat/tasks", &json!({"action":"list"})))
            );
            if op == Operation::Delete {
                assert!(chat.tasks.confirming.is_none());
            }
            reply(&mut chat, &mut api, Ok(json!({"ok":true,"tasks":[]})));
            assert!(chat.tasks.editor.is_none());
            assert!(
                chat.tasks.request_id().is_none(),
                "a conflicting delete cannot save or recreate"
            );
            assert!(chat.tasks.error.is_some());
        }
    }

    #[test]
    fn save_conflict_retains_draft_until_current_task_is_reviewed() {
        let (mut chat, mut api) = fixture();
        load(&mut chat, &mut api);
        click_label(&mut chat, &mut api, "Edit task");
        chat.tasks.editor.as_mut().unwrap().draft.prompt = "route_count".into();
        click_label(&mut chat, &mut api, "Save paused");
        reply(
            &mut chat,
            &mut api,
            Ok(
                json!({"ok":false,"error":{"code":"task_revision_conflict","message":"Changed","retryable":false}}),
            ),
        );
        let list = chat
            .tasks
            .request_id()
            .expect("conflict fetches current list");
        assert_eq!(
            api.recorded_test_request(list),
            Some(("/host/chat/tasks", &json!({"action":"list"})))
        );
        let pending = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            !pending
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Reviewed, keep my draft"))
        );
        reply(
            &mut chat,
            &mut api,
            Ok(json!({"ok":true,"tasks":[{
                "id":"task-a","revision":2,"title":"Server version","interval_minutes":90,
                "model":"Exact-Model[1m]","prompt":"model_count + 1","enabled":true
            }]})),
        );
        let reviewed = chat_frame(&mut chat, &mut api, vec![]);
        assert!(
            reviewed
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Reviewed, keep my draft"))
        );
        assert_eq!(
            chat.tasks.editor.as_ref().unwrap().draft.prompt,
            "route_count"
        );
        click_label(&mut chat, &mut api, "Reviewed, keep my draft");
        assert_eq!(
            chat.tasks
                .editor
                .as_ref()
                .unwrap()
                .key
                .as_ref()
                .unwrap()
                .revision,
            2
        );
        assert_eq!(
            chat.tasks.editor.as_ref().unwrap().draft.prompt,
            "route_count"
        );
        click_label(&mut chat, &mut api, "Save paused");
        let save = chat.tasks.request_id().unwrap();
        assert_eq!(
            api.recorded_test_request(save),
            Some((
                "/host/chat/tasks",
                &json!({
                    "action":"save","enabled":false,"id":"task-a","revision":2,
                    "draft":{"title":"Local check","interval_minutes":60,"model":"Exact-Model[1m]","prompt":"route_count"}
                })
            ))
        );
    }

    #[test]
    fn failed_conflict_refresh_keeps_review_blocked_until_retry_succeeds() {
        let (mut chat, mut api) = fixture();
        load(&mut chat, &mut api);
        chat.tasks.editor = Some(Editor::new(
            draft(),
            Some(Key {
                id: "task-a".into(),
                revision: 1,
            }),
            false,
        ));
        chat.tasks.editor.as_mut().unwrap().draft.prompt = "route_count".into();
        chat.tasks
            .send(&mut api, Operation::Save, json!({"action":"save"}));
        reply(
            &mut chat,
            &mut api,
            Ok(
                json!({"ok":false,"error":{"code":"task_revision_conflict","message":"Changed","retryable":false}}),
            ),
        );
        reply(&mut chat, &mut api, Err("offline".into()));
        let pending = chat_frame(&mut chat, &mut api, vec![]);
        assert!(pending.platform_output.accesskit_update.as_ref().unwrap().nodes.iter().any(
            |(_, node)| node.label() == Some("offline") || node.value() == Some("offline")
        ));
        assert!(
            !pending
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Reviewed, keep my draft"))
        );
        chat.tasks.refresh_at = Some(Instant::now() - REFRESH);
        chat.tasks.poll(&mut api, true);
        reply(&mut chat, &mut api, Ok(json!({"ok":true,"tasks":[row(2)]})));
        assert_eq!(
            chat.tasks.editor.as_ref().unwrap().revision,
            Revision::Review
        );
    }

    #[test]
    fn action_error_stays_visible_while_prompt_content_scrolls() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open = true;
        chat.tasks.error = Some("Save failed".into());
        chat.tasks.editor = Some(Editor::new(
            Draft {
                title: "Long prompt".into(),
                interval: 60,
                model: "Exact-Model[1m]".into(),
                prompt: "model_count\n".repeat(300),
            },
            None,
            true,
        ));
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let error = control_rect(&out, |node| {
            node.label() == Some("Save failed") || node.value() == Some("Save failed")
        });
        let prompt = control_rect(&out, |node| {
            node.role() == egui::accesskit::Role::MultilineTextInput
        });
        assert!(
            error.bottom() < prompt.top(),
            "error stays above scroll surface: {error:?} {prompt:?}"
        );
        chat_frame(
            &mut chat,
            &mut api,
            vec![
                egui::Event::PointerMoved(egui::pos2(prompt.center().x, prompt.top() + 20.)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0., -20.),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let scrolled = chat_frame(&mut chat, &mut api, vec![]);
        let moved_prompt = control_rect(&scrolled, |node| {
            node.role() == egui::accesskit::Role::MultilineTextInput
        });
        assert_eq!(
            error,
            control_rect(&scrolled, |node| {
                node.label() == Some("Save failed") || node.value() == Some("Save failed")
            })
        );
        assert!(
            moved_prompt.top() < prompt.top(),
            "prompt scrolls while error remains fixed"
        );
    }

    #[test]
    fn title_change_keeps_preview_but_prompt_change_clears_it() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open = true;
        let mut editor = Editor::new(draft(), None, true);
        editor.preview = Some("2".into());
        chat.tasks.editor = Some(editor);
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let title = control_rect(&out, |node| node.role() == egui::accesskit::Role::TextInput);
        chat_frame(&mut chat, &mut api, click_at(title.center()));
        chat_frame(
            &mut chat,
            &mut api,
            vec![egui::Event::Text(" renamed".into())],
        );
        assert_eq!(
            chat.tasks.editor.as_ref().unwrap().preview.as_deref(),
            Some("2")
        );
        let out = chat_frame(&mut chat, &mut api, vec![]);
        let prompt = control_rect(&out, |node| {
            node.role() == egui::accesskit::Role::MultilineTextInput
        });
        chat_frame(&mut chat, &mut api, click_at(prompt.center()));
        chat_frame(&mut chat, &mut api, vec![egui::Event::Text(" ".into())]);
        assert!(chat.tasks.editor.as_ref().unwrap().preview.is_none());
    }

    #[test]
    fn clean_back_closes_without_confirmation() {
        let (mut chat, mut api) = fixture();
        api.context().enable_accesskit();
        chat.tasks.open = true;
        chat.tasks.editor = Some(Editor::new(
            draft(),
            Some(Key {
                id: "task-a".into(),
                revision: 1,
            }),
            false,
        ));
        click_label(&mut chat, &mut api, "Back to tasks");
        assert!(chat.tasks.open);
        assert!(chat.tasks.editor.is_none());
    }
}
