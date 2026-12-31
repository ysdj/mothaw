//! Local scheduled checks. The assistant contributes only a draft, never a task ID or action.
use super::{Api, REQUEST_TIMEOUT, Request, SemiboldText, egui, kit, lucide, successful, text};
use serde_json::{Value, json};
use std::time::Duration;
use web_time::Instant;

const REFRESH: Duration = Duration::from_secs(15);

#[derive(Clone, PartialEq)]
pub(super) struct Draft {
    title: String,
    interval: u64,
    script: String,
}

impl Draft {
    pub(super) fn parse(value: &Value) -> Option<Self> {
        let draft = Self {
            title: value["title"].as_str()?.into(),
            interval: value["interval_minutes"].as_u64()?,
            script: value["script"].as_str()?.into(),
        };
        draft.valid().then_some(draft)
    }

    fn valid_script(&self) -> bool {
        self.script.len() <= 4096 && !self.script.trim().is_empty()
    }

    fn valid(&self) -> bool {
        !self.title.trim().is_empty()
            && self.title.len() <= 160
            && !self.title.chars().any(char::is_control)
            && (1..=10080).contains(&self.interval)
            && self.valid_script()
    }

    fn body(&self) -> Value {
        json!({"title":self.title.trim(),"interval_minutes":self.interval,"script":self.script})
    }

    pub(super) fn bytes(&self) -> usize {
        self.title.len() + self.script.len()
    }

    fn cadence(&self, en: bool) -> String {
        let n = self.interval;
        if en {
            format!("Every {n} min")
        } else {
            format!("每 {n} 分钟")
        }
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
                self.cadence(en)
            ),
        );
        kit::Button::secondary(text(en, "Review script", "查看并编辑脚本"))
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

struct Task {
    key: Key,
    draft: Draft,
    enabled: bool,
    next: Option<i64>,
    last: Option<i64>,
    result: Option<String>,
}

impl Task {
    fn parse(row: &Value) -> Option<Self> {
        Some(Self {
            key: Key {
                id: row["id"].as_str()?.into(),
                revision: row["revision"].as_u64()?,
            },
            draft: Draft::parse(row)?,
            enabled: row["enabled"].as_bool()?,
            next: row["next_run_at"].as_i64(),
            last: row["last_run_at"].as_i64(),
            result: row["last_result"].as_str().map(str::to_owned),
        })
    }
}

fn timestamp(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|time| crate::settings::format_action_timestamp(&time.to_rfc3339()))
        .unwrap_or_default()
}

struct Editor {
    draft: Draft,
    original: Draft,
    key: Option<Key>,
    from_chat: bool,
    preview: Option<String>,
    fields: Vec<egui::Id>,
    conflicted: bool,
    latest_checked: bool,
    latest: Option<Key>,
}

impl Editor {
    fn new(draft: Draft, key: Option<Key>, from_chat: bool) -> Self {
        Self {
            original: draft.clone(),
            draft,
            key,
            from_chat,
            preview: None,
            fields: Vec::new(),
            conflicted: false,
            latest_checked: false,
            latest: None,
        }
    }

    fn fields(&mut self, ui: &mut egui::Ui, en: bool) -> (bool, bool) {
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
        let script_label = ui.horizontal(|ui| {
            let label = ui.label(text(en, "Rhai script", "Rhai 脚本"));
            kit::help_button(ui, text(en,
                "Read-only: gateway_state, model_count, route_count (chat deployments), has_model(\"Public ID\"). Return text, a number or a boolean. No shell, files or network.",
                "只读：gateway_state、model_count、route_count（对话部署数）、has_model(\"公开模型名\")。结果为文本、数字或布尔值，不访问 Shell、文件或网络。"), en);
            label
        }).inner;
        let mut script = ui
            .add(
                egui::TextEdit::multiline(&mut draft.script)
                    .id_salt("task-script")
                    .font(egui::TextStyle::Monospace)
                    .desired_width(ui.available_width())
                    .desired_rows(6),
            )
            .labelled_by(script_label.id);
        crate::form::edit_menu(ui, &mut script, &mut draft.script, false, true);
        self.fields = vec![title.id, interval.id, script.id];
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
        if draft.script.trim().is_empty() {
            kit::hint(
                ui,
                text(
                    en,
                    "Add a script before running a preview.",
                    "试运行前请填写脚本。",
                ),
            );
        }
        if draft.script.len() > 4096 || draft.title.len() > 160 {
            kit::error_text(
                ui,
                text(
                    en,
                    "Maximum: 160 bytes for the name, 4,096 for the script.",
                    "名称最多 160 字节，脚本最多 4096 字节。",
                ),
            );
        }
        (title.changed() || interval.changed(), script.changed())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    List,
    Preview,
    Save,
    Pause,
    Delete,
    CheckRevision,
}

#[derive(Default)]
pub(super) struct Tasks {
    pub(super) open: bool,
    rows: Vec<Task>,
    editor: Option<Editor>,
    confirming: Option<Key>,
    request: Option<(Request, Operation)>,
    refresh_at: Option<Instant>,
    error: Option<String>,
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
        self.request.as_ref().is_some_and(|(_, op)| {
            matches!(op, Operation::Save | Operation::Pause | Operation::Delete)
        })
    }

    fn send(&mut self, api: &mut Api, op: Operation, body: Value) {
        if self.writing() || !super::Chatbox::authorized(api) {
            return;
        }
        self.discard(api);
        self.error = None;
        self.request = Some((Request::send(api, "tasks", body), op));
    }

    pub(super) fn open_list(&mut self, api: &mut Api) {
        self.open = true;
        self.confirming = None;
        self.refresh(api);
    }

    fn refresh(&mut self, api: &mut Api) {
        if self.request.is_none() {
            self.send(api, Operation::List, json!({"action":"list"}));
        }
    }

    pub(super) fn review(&mut self, api: &mut Api, draft: Draft) {
        self.open = true;
        self.error = None;
        self.editor = Some(Editor::new(draft, None, true));
        self.confirming = None;
        if self.pending(Operation::List) {
            self.discard(api);
        }
    }

    pub(super) fn poll(&mut self, api: &mut Api, visible: bool) {
        if let Some((request, op)) = self.request.take() {
            let reply = if let Some(reply) = api.take(request.id) {
                successful(reply)
            } else if request.sent.elapsed() >= REQUEST_TIMEOUT {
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
            self.refresh_at = Some(Instant::now() + REFRESH);
            let outcome = reply.and_then(|value| self.accept(api, op, &value));
            if outcome.is_err() && op != Operation::List {
                self.error = outcome.err();
            } else if op == Operation::List {
                self.error = outcome.err();
            } else {
                self.error = None;
            }
        }
        if visible && self.open && self.editor.is_none() {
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
            if op == Operation::Save {
                self.clear_editor(api.context());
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

    /// The only navigation that fills the chat composer is an explicit request for a draft.
    pub(super) fn show(&mut self, ui: &mut egui::Ui, api: &mut Api) -> bool {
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
            if !editing {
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
                        self.refresh(api);
                    }
                });
            }
        });
        if back {
            self.open = self.editor.as_ref().is_some_and(|editor| !editor.from_chat);
            if self.pending(Operation::Preview) {
                self.discard(api);
            }
            self.clear_editor(ui.ctx());
            self.confirming = None;
            if self.open {
                self.refresh(api);
            }
            return false;
        }
        ui.add_space(4.);
        kit::divider(ui);
        crate::scroll::PersistentVertical::new()
            .id_salt(("task-view", editing))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_max_width(
                    (ui.available_width() - crate::scroll::SCROLLER_STRIP_WIDTH).max(0.),
                );
                ui.add_space(6.);
                if let Some(error) = &self.error {
                    kit::error_text(ui, error);
                }
                if editing {
                    self.edit(ui, api);
                    false
                } else {
                    self.list(ui, api)
                }
            })
            .inner
    }

    fn edit(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        let saving = self.pending(Operation::Save);
        let (metadata_changed, script_changed) = ui
            .add_enabled_ui(!saving, |ui| self.editor.as_mut().unwrap().fields(ui, en))
            .inner;
        if script_changed {
            if self.pending(Operation::Preview) {
                self.discard(api);
            }
            self.editor.as_mut().unwrap().preview = None;
        }
        if metadata_changed || script_changed {
            self.error = None;
        }
        let editor = self.editor.as_ref().unwrap();
        let idle = self.request.is_none();
        let can_save = idle && editor.draft.valid();
        let mut save = None;
        ui.add_space(4.);
        let preview = kit::Button::secondary(text(en, "Run preview", "试运行"))
            .icon(&lucide::PLAY)
            .enabled(idle && editor.draft.valid_script())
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
                    ui.add(egui::Label::new(result).wrap().selectable(true));
                });
            });
        }
        ui.add_space(8.);
        ui.horizontal_wrapped(|ui| {
            if kit::Button::secondary(text(en, "Save paused", "保存并暂停"))
                .enabled(can_save)
                .show(ui)
                .clicked()
            {
                save = Some(false);
            }
            let enable = kit::Button::primary(text(en, "Save and enable", "保存并启用"))
                .enabled(can_save && editor.preview.is_some())
                .show(ui);
            if editor.preview.is_none() {
                kit::tooltip(
                    ui,
                    &enable,
                    text(en, "Run a preview first", "请先试运行当前脚本"),
                );
            }
            if enable.clicked() {
                save = Some(true);
            }
        });
        if preview {
            let body = json!({"action":"preview","draft":editor.draft.body()});
            self.editor.as_mut().unwrap().preview = None;
            self.send(api, Operation::Preview, body);
        } else if let Some(enabled) = save {
            let mut body = json!({"action":"save","draft":editor.draft.body(),"enabled":enabled});
            if let Some(key) = &editor.key {
                key.attach(&mut body);
            }
            self.send(api, Operation::Save, body);
        }
    }

    fn list(&mut self, ui: &mut egui::Ui, api: &mut Api) -> bool {
        let en = api.english();
        let available = !self.writing();
        let ask = ui
            .horizontal_wrapped(|ui| {
                let ask = kit::Button::primary(text(en, "Ask assistant", "让助手起草"))
                    .icon(&lucide::MESSAGE_SQUARE_TEXT)
                    .show(ui)
                    .clicked();
                if kit::Button::secondary(text(en, "Write script", "手写脚本"))
                    .icon(&lucide::SQUARE_PEN)
                    .enabled(available)
                    .show(ui)
                    .clicked()
                {
                    let draft = Draft {
                        title: String::new(),
                        interval: 60,
                        script: "gateway_state".into(),
                    };
                    self.editor = Some(Editor::new(draft, None, false));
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
        if self.rows.is_empty() && self.error.is_none() {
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
                ui.add(egui::Label::new(egui::RichText::new(&row.draft.title).semibold()).wrap());
                let status = if row.enabled { text(en,"Enabled","已启用") } else { text(en,"Paused","已暂停") };
                kit::hint(ui, &format!("{status}  {}", row.draft.cadence(en)));
                if let Some(next) = row.next { kit::hint(ui, &format!("{}  {}", text(en,"Next run","下次运行"), timestamp(next))); }
                if let Some(last) = row.last {
                    kit::hint(ui, &format!("{}  {}", text(en,"Last run","上次运行"), timestamp(last)));
                    if let Some(result) = &row.result { ui.add(egui::Label::new(result).wrap().selectable(true)); }
                }
                if self.confirming.as_ref() == Some(&row.key) {
                    ui.label(text(en,"Delete this task?", "删除此任务？"));
                    ui.horizontal(|ui| {
                        if kit::Button::secondary(text(en,"Cancel","取消")).show(ui).clicked() { self.confirming = None; }
                        if kit::Button::destructive(text(en,"Delete task","删除任务")).enabled(available).show(ui).clicked() {
                            let mut body = json!({"action":"delete"});
                            row.key.attach(&mut body);
                            action = Some((Operation::Delete, body));
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        if kit::tool_button(ui,&lucide::SQUARE_PEN,text(en,"Edit task","编辑任务"),available).clicked() {
                            self.editor = Some(Editor::new(row.draft.clone(), Some(row.key.clone()), false));
                        }
                        if row.enabled {
                            if kit::tool_button(ui,&lucide::PAUSE,text(en,"Pause task","暂停任务"),available).clicked() {
                                let mut body = json!({"action":"save","draft":row.draft.body(),"enabled":false});
                                row.key.attach(&mut body);
                                action = Some((Operation::Pause, body));
                            }
                        } else if kit::tool_button(ui,&lucide::PLAY,text(en,"Review and enable","预览并启用"),available).clicked() {
                            self.editor = Some(Editor::new(row.draft.clone(), Some(row.key.clone()), false));
                        }
                        if kit::tool_button(ui,&lucide::TRASH_2,text(en,"Delete task","删除任务"),available).clicked() {
                            self.confirming = Some(row.key.clone());
                        }
                    });
                }
                ui.add_space(6.);
            });
        }
        if self.editor.is_some() {
            self.confirming = None;
            self.error = None;
            if self.pending(Operation::List) {
                self.discard(api);
            }
        }
        if let Some((op, body)) = action {
            self.confirming = None;
            self.send(api, op, body);
        }
        false
    }
}
