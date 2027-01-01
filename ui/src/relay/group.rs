use super::{DOMAIN, rows, text};
use crate::SemiboldText;
use crate::providers::table;
use crate::providers::viewport::ChildViewport;
use crate::settings::{
    DecisionResult, SecretField, SecretOutcome, decision_buttons, show_decision_viewport,
};
use crate::theme::ThemeTokens;
use crate::{Api, kit};
use eframe::egui::{self, Color32, Ui};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use web_time::{SystemTime, UNIX_EPOCH};

#[cfg(target_os = "windows")]
const WINDOW_WIDTH: f32 = 590.;
#[cfg(not(target_os = "windows"))]
const WINDOW_WIDTH: f32 = 583.;
const LIST_WIDTH: f32 = 344.;
const DETAIL_WIDTH: f32 = 189.;
const COLUMN_GAP: f32 = 18.;
const ROW_HEIGHT: f32 = kit::TABLE_ROW_HEIGHT;
const HEADER_HEIGHT: f32 = kit::TABLE_HEADER_HEIGHT;
const INSET: f32 = 16.;
const LIST_TOP: f32 = 86.;
const MODEL_ROW_HEIGHT: f32 = 17.;
const BASE_WINDOW_HEIGHT: f32 = 172.;
const FIT_CONTENT_BASE: f32 = 287.;

#[derive(Clone)]
struct KeyRow {
    id: String,
    name: String,
    group_id: String,
    group_name: String,
    original_name: String,
    original_group_id: String,
    enabled: bool,
    original_enabled: bool,
    draft: bool,
    preview: bool,
    deleted: bool,
    models: std::sync::Arc<[String]>,
    linked_model_count: u64,
    hint: String,
}

impl KeyRow {
    fn from_resource(resource: &Value) -> Self {
        let id = text(&resource["id"]).to_owned();
        let api_name = text(&resource["api_name"]);
        let name = if api_name.is_empty() {
            text(&resource["name"]).to_owned()
        } else {
            api_name.to_owned()
        };
        let group_id = text(&resource["group_id"]).to_owned();
        let group_name = text(&resource["group_name"]).to_owned();
        let enabled = resource["enabled"] != false;
        Self {
            id,
            name: name.clone(),
            group_id: group_id.clone(),
            group_name,
            original_name: name,
            original_group_id: group_id,
            enabled,
            original_enabled: enabled,
            draft: false,
            preview: false,
            deleted: false,
            models: rows(&resource["models"])
                .iter()
                .filter_map(Value::as_str)
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
                .collect(),
            linked_model_count: resource["linked_model_count"].as_u64().unwrap_or_default(),
            hint: text(&resource["key_hint"]).to_owned(),
        }
    }
}

enum Job {
    Action(&'static str, Value),
    Apply,
}

/// Only an explicit display or copy request owns a read lease. Never keep a
/// cache of other rows' secret values while browsing the table.
#[derive(Default)]
struct KeyAccess {
    id: String,
    field: SecretField,
    reveal: bool,
    copy: bool,
}

pub(crate) struct GroupSheet {
    account_label: String,
    account_id: String,
    account_type: String,
    groups: Vec<Value>,
    baseline: Vec<KeyRow>,
    manual_snapshot: Option<Vec<KeyRow>>,
    rows: Vec<KeyRow>,
    selection: table::Selection,
    confirm_delete: bool,
    name_edit: Option<(String, String)>,
    auto_grouping: bool,
    original_auto_grouping: bool,
    status: Option<(bool, String)>,
    confirm_close: bool,
    saving: bool,
    // Once Core has accepted an action, retry only the unfinished queue.
    staged: bool,
    revision: u64,
    queue: VecDeque<Job>,
    current: Option<u64>,
    close_after_apply: bool,
    pending_window_close: bool,
    key: Option<KeyAccess>,
    last_height: f32,
    loading: bool,
}

fn multiplier(group: Option<&Value>) -> String {
    group
        .and_then(|group| group["multiplier"].as_f64())
        .map(|rate| format!("×{rate}"))
        .unwrap_or_default()
}

fn group_secret_value_state(
    loading: bool,
    reading: bool,
    failed: bool,
    value: &str,
    has_selected: bool,
    configured: bool,
) -> kit::SecretValueState {
    if loading || reading {
        kit::SecretValueState::Loading
    } else if failed {
        kit::SecretValueState::Unavailable
    } else if !value.is_empty() {
        kit::SecretValueState::Ready
    } else if !has_selected || !configured {
        kit::SecretValueState::Empty
    } else {
        kit::SecretValueState::Unavailable
    }
}

#[cfg(test)]
mod secret_value_state_tests {
    use super::group_secret_value_state;
    use crate::kit::SecretValueState;

    #[test]
    fn group_secret_value_state_distinguishes_loading_empty_ready_and_failed() {
        assert_eq!(
            group_secret_value_state(true, false, false, "", true, true),
            SecretValueState::Loading
        );
        assert_eq!(
            group_secret_value_state(false, true, false, "", true, true),
            SecretValueState::Loading
        );
        assert_eq!(
            group_secret_value_state(false, false, false, "", false, false),
            SecretValueState::Empty
        );
        assert_eq!(
            group_secret_value_state(false, false, false, "", true, false),
            SecretValueState::Empty
        );
        assert_eq!(
            group_secret_value_state(false, false, false, "secret", true, true),
            SecretValueState::Ready
        );
        assert_eq!(
            group_secret_value_state(false, false, true, "", true, true),
            SecretValueState::Unavailable
        );
        assert_eq!(
            group_secret_value_state(false, false, false, "", true, true),
            SecretValueState::Unavailable
        );
    }
}

impl GroupSheet {
    pub(crate) fn new(account: &Value, revision: u64, english: bool) -> Self {
        let groups = rows(&account["groups"]).to_vec();
        let baseline: Vec<KeyRow> = rows(&account["resources"])
            .iter()
            .filter(|resource| !text(&resource["id"]).starts_with("pending-"))
            .map(KeyRow::from_resource)
            .collect();
        let auto_grouping = account["auto_grouping"] == true;
        let rows = if auto_grouping {
            Self::auto_layout(&baseline, &groups, english)
        } else {
            baseline.clone()
        };
        let mut selection = table::Selection::default();
        if let Some(first) = rows.first() {
            selection.sync(&first.id);
        }
        Self {
            account_label: super::account_display_name(account, english),
            account_id: text(&account["id"]).to_owned(),
            account_type: text(&account["type"]).to_owned(),
            groups,
            baseline,
            manual_snapshot: None,
            rows,
            selection,
            confirm_delete: false,
            name_edit: None,
            auto_grouping,
            original_auto_grouping: auto_grouping,
            status: None,
            confirm_close: false,
            saving: false,
            staged: false,
            revision,
            queue: VecDeque::new(),
            current: None,
            close_after_apply: false,
            pending_window_close: false,
            key: None,
            last_height: 0.,
            loading: false,
        }
    }

    pub(crate) fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    fn fitted_height(baseline: &[KeyRow], rows: &[KeyRow]) -> f32 {
        let model_grid_rows = |rows: &[KeyRow]| {
            rows.iter()
                .map(|row| row.models.len())
                .max()
                .unwrap_or_default()
                .clamp(3, 12) as f32
        };
        if cfg!(target_os = "windows") {
            let models_height = model_grid_rows(rows) * MODEL_ROW_HEIGHT;
            return 560. + (256. + models_height - 300.).max(0.);
        }
        let list_height =
            (((baseline.len() + 1) as f32) * ROW_HEIGHT + 2. + HEADER_HEIGHT).clamp(120., 360.);
        let fitting = (FIT_CONTENT_BASE + model_grid_rows(baseline) * MODEL_ROW_HEIGHT).min(900.);
        (BASE_WINDOW_HEIGHT + list_height).max(fitting)
    }

    fn ungrouped_label(english: bool) -> &'static str {
        if english { "No group" } else { "未分组" }
    }

    fn group_option_name(group: &Value, english: bool) -> String {
        let name = text(&group["name"]);
        if name.is_empty() {
            Self::ungrouped_label(english).to_owned()
        } else {
            name.to_owned()
        }
    }

    fn auto_layout(source: &[KeyRow], groups: &[Value], english: bool) -> Vec<KeyRow> {
        let layout_groups: Vec<&Value> = groups
            .iter()
            .filter(|group| !text(&group["id"]).is_empty())
            .collect();
        if layout_groups.is_empty() {
            return source.to_vec();
        }
        let present: HashSet<&str> = source
            .iter()
            .filter(|row| !row.draft && !row.group_id.is_empty())
            .map(|row| row.group_id.as_str())
            .collect();
        let mut kept_ids = HashSet::new();
        let mut staged = Vec::new();
        for row in source {
            if row.preview {
                continue;
            }
            if row.draft || row.deleted {
                staged.push(row.clone());
                continue;
            }
            if row.group_id.is_empty() {
                continue;
            }
            let Some(group) = layout_groups
                .iter()
                .find(|group| text(&group["id"]) == row.group_id)
            else {
                continue;
            };
            let group_id = text(&group["id"]);
            if !kept_ids.insert(group_id.to_owned()) {
                continue;
            }
            let name = Self::group_option_name(group, english);
            staged.push(KeyRow {
                name: name.clone(),
                group_name: name,
                enabled: true,
                ..row.clone()
            });
        }
        for group in layout_groups {
            let group_id = text(&group["id"]);
            if kept_ids.contains(group_id) || present.contains(group_id) {
                continue;
            }
            let name = Self::group_option_name(group, english);
            staged.push(KeyRow {
                id: format!("draft-{group_id}"),
                name: name.clone(),
                group_id: group_id.to_owned(),
                group_name: name.clone(),
                original_name: name,
                original_group_id: group_id.to_owned(),
                enabled: true,
                original_enabled: true,
                draft: true,
                preview: true,
                deleted: false,
                models: Default::default(),
                linked_model_count: 0,
                hint: String::new(),
            });
        }
        staged
    }

    pub(crate) fn dirty(&self) -> bool {
        if let Some((id, value)) = &self.name_edit {
            let value = value.trim();
            if !value.is_empty()
                && self
                    .rows
                    .iter()
                    .find(|row| row.id == id.as_str())
                    .is_some_and(|row| row.name != value)
            {
                return true;
            }
        }
        if self.auto_grouping != self.original_auto_grouping {
            return true;
        }
        let comparison = self.manual_snapshot.as_deref().unwrap_or(&self.baseline);
        let preview_ids: HashSet<&str> = comparison
            .iter()
            .filter(|row| !row.draft)
            .map(|row| row.id.as_str())
            .collect();
        if self.auto_grouping {
            return self.rows.iter().any(|row| {
                if row.preview {
                    return false;
                }
                if row.draft {
                    return !row.name.trim().is_empty();
                }
                if preview_ids.contains(row.id.as_str()) {
                    return row.enabled != row.original_enabled;
                }
                (!self.invalid_name(row) && row.name != row.original_name)
                    || row.group_id != row.original_group_id
                    || row.enabled != row.original_enabled
            });
        }
        self.rows.iter().any(|row| {
            if row.preview {
                return false;
            }
            if row.draft {
                return !row.name.trim().is_empty();
            }
            (!self.invalid_name(row) && row.name != row.original_name)
                || row.group_id != row.original_group_id
                || row.enabled != row.original_enabled
        }) || self.rows.iter().any(|row| row.deleted && !row.draft)
    }

    fn invalid_name(&self, row: &KeyRow) -> bool {
        !row.draft && !row.deleted && row.name.trim().is_empty()
    }

    fn has_invalid_name(&self) -> bool {
        self.rows.iter().any(|row| self.invalid_name(row))
    }

    fn group_label(&self, row: &KeyRow, en: bool) -> String {
        if row.group_id.is_empty() {
            return Self::ungrouped_label(en).to_owned();
        }
        self.groups
            .iter()
            .find(|group| text(&group["id"]) == row.group_id)
            .map(|group| {
                let name = text(&group["name"]);
                if name.is_empty() {
                    Self::ungrouped_label(en).to_owned()
                } else {
                    name.to_owned()
                }
            })
            .unwrap_or_else(|| {
                if row.group_name.is_empty() {
                    row.group_id.clone()
                } else {
                    row.group_name.clone()
                }
            })
    }

    fn rate(&self, row: &KeyRow, original: bool) -> String {
        let group_id = if original {
            &row.original_group_id
        } else {
            &row.group_id
        };
        let group = self
            .groups
            .iter()
            .find(|group| text(&group["id"]) == group_id.as_str());
        if group.is_none() {
            return String::new();
        }
        multiplier(group)
    }

    fn selected_id(&self) -> Option<&str> {
        let selected = &self.selection.selected;
        (selected.len() == 1)
            .then(|| selected.first().map(String::as_str))
            .flatten()
    }

    fn selected_row(&self) -> Option<&KeyRow> {
        let id = self.selected_id()?;
        self.rows.iter().find(|row| row.id == id)
    }

    fn selected_rows(&self) -> impl Iterator<Item = &KeyRow> {
        self.rows
            .iter()
            .filter(|row| self.selection.selected.contains(&row.id))
    }

    fn commit_name_edit(&mut self) {
        let Some((id, value)) = self.name_edit.take() else {
            return;
        };
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == id) {
            row.name = value.to_owned();
        }
    }

    fn add_draft(&mut self, en: bool) {
        self.commit_name_edit();
        let Some(group) = self
            .groups
            .iter()
            .find(|group| !text(&group["id"]).is_empty())
            .or_else(|| self.groups.first())
        else {
            return;
        };
        let base = if en { "New API key" } else { "新 API 密钥" };
        let mut name = base.to_owned();
        let mut suffix = 2;
        while self.rows.iter().any(|row| row.name == name) {
            name = format!("{base} {suffix}");
            suffix += 1;
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let id = format!("draft:{stamp}:{}", self.rows.len());
        let group_id = text(&group["id"]).to_owned();
        let group_name = Self::group_option_name(group, en);
        self.rows.push(KeyRow {
            id: id.clone(),
            name: name.clone(),
            group_id: group_id.clone(),
            group_name,
            original_name: String::new(),
            original_group_id: group_id,
            enabled: true,
            original_enabled: true,
            draft: true,
            preview: false,
            deleted: false,
            models: Default::default(),
            linked_model_count: 0,
            hint: String::new(),
        });
        self.selection.sync(&id);
    }

    fn selected_delete_impact(&self) -> (usize, u64) {
        self.selected_rows()
            .filter(|row| !row.draft && !row.deleted)
            .fold((0, 0), |(key_count, model_count), row| {
                (
                    key_count + 1,
                    model_count.saturating_add(row.linked_model_count),
                )
            })
    }

    fn request_remove_selected(&mut self) {
        if self.saving || self.staged || self.loading || self.auto_grouping || self.confirm_delete {
            return;
        }
        if self.selected_delete_impact().1 > 0 {
            self.confirm_delete = true;
        } else {
            self.remove_selected();
        }
    }

    fn answer_delete(&mut self, answer: DecisionResult) {
        if !self.confirm_delete || answer == DecisionResult::Open {
            return;
        }
        self.confirm_delete = false;
        if answer == DecisionResult::Confirm {
            self.remove_selected();
        }
    }

    // Replacing the body keeps the selection fixed until a decision. The
    // destructive button must be activated explicitly, not by a default Enter.
    fn delete_question(&mut self, ui: &mut Ui, english: bool, close: bool) {
        let (keys, models) = self.selected_delete_impact();
        let cancel =
            close || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if cancel {
            self.answer_delete(DecisionResult::Cancel);
            ui.ctx().request_repaint();
            return;
        }
        egui::Frame::NONE.inner_margin(16).show(ui, |ui| {
            ui.heading(if english { "Delete linked models too?" } else { "同时删除关联模型？" });
            ui.add_space(10.);
            ui.label(if english {
                format!("Saving will delete the selected keys ({keys}) and their linked models ({models}). You can undo this before saving.")
            } else {
                format!("保存时将删除选中的 {keys} 把密钥和关联的 {models} 个模型。保存前可以撤销。")
            });
            ui.add_space(16.);
            let result = decision_buttons(
                ui, if english { "Cancel" } else { "取消" },
                if english { "Mark for deletion" } else { "标记删除" }, kit::DecisionKind::Destructive,
            );
            if result != DecisionResult::Open {
                self.answer_delete(result);
                ui.ctx().request_repaint();
            }
        });
    }

    fn remove_selected(&mut self) {
        self.commit_name_edit();
        if self.selection.selected.is_empty() {
            return;
        }
        let selected_ids = &self.selection.selected;
        let first_index = self
            .rows
            .iter()
            .position(|row| selected_ids.contains(&row.id))
            .unwrap_or(0);
        self.rows
            .retain(|row| !(selected_ids.contains(&row.id) && row.draft));
        let owned: Vec<bool> = self
            .rows
            .iter()
            .filter(|row| selected_ids.contains(&row.id) && !row.draft)
            .map(|row| row.deleted)
            .collect();
        let restore = !owned.is_empty() && owned.iter().all(|deleted| *deleted);
        for row in self
            .rows
            .iter_mut()
            .filter(|row| selected_ids.contains(&row.id) && !row.draft)
        {
            row.deleted = !restore;
        }
        let surviving: Vec<_> = self
            .rows
            .iter()
            .filter(|row| selected_ids.contains(&row.id))
            .map(|row| row.id.clone())
            .collect();
        self.selection.clear();
        if let Some(first) = surviving.first() {
            self.selection.sync(first);
            self.selection.selected.extend(surviving);
        } else if let Some(row) = self
            .rows
            .get(first_index.min(self.rows.len().saturating_sub(1)))
        {
            self.selection.sync(&row.id);
        }
    }

    fn toggle_auto(&mut self, enabled: bool, english: bool) {
        self.commit_name_edit();
        if enabled {
            if self.manual_snapshot.is_none() && !self.original_auto_grouping {
                self.manual_snapshot = Some(self.rows.clone());
            }
            let source = self
                .manual_snapshot
                .as_deref()
                .unwrap_or(&self.baseline)
                .to_vec();
            self.rows = Self::auto_layout(&source, &self.groups, english);
        } else {
            self.rows = self
                .manual_snapshot
                .take()
                .unwrap_or_else(|| self.baseline.clone());
        }
        self.auto_grouping = enabled;
        self.selection.clear();
        if let Some(first) = self.rows.first() {
            self.selection.sync(&first.id);
        }
    }

    fn build_queue(&mut self) {
        self.queue.clear();
        let account_id = self.account_id.clone();
        let comparison = self.manual_snapshot.as_deref().unwrap_or(&self.baseline);
        let preview_ids: HashSet<&str> = comparison
            .iter()
            .filter(|row| !row.draft)
            .map(|row| row.id.as_str())
            .collect();
        let turning_off = self.original_auto_grouping && !self.auto_grouping;
        let turning_on = !self.original_auto_grouping && self.auto_grouping;
        if turning_off {
            self.queue.push_back(Job::Action(
                "api_key.set_auto_grouping",
                json!({"account_id": account_id, "enabled": false}),
            ));
        }
        for row in self
            .rows
            .iter()
            .filter(|row| row.draft && !row.deleted && !row.name.trim().is_empty())
        {
            let mut payload = json!({
                "account_id": account_id,
                "name": row.name.trim(),
                "enabled": true,
            });
            if !row.group_id.is_empty() {
                payload["group_id"] = json!(row.group_id);
            }
            self.queue.push_back(Job::Action("api_key.create", payload));
        }
        for row in self.rows.iter().filter(|row| !row.draft && !row.deleted) {
            if self.auto_grouping && preview_ids.contains(row.id.as_str()) {
                continue;
            }
            if row.name != row.original_name {
                self.queue.push_back(Job::Action(
                    "api_key.update",
                    json!({
                        "account_id": account_id,
                        "resource_id": row.id,
                        "name": row.name.trim(),
                    }),
                ));
            }
            if row.group_id != row.original_group_id {
                self.queue.push_back(Job::Action(
                    "api_key.set_group",
                    json!({
                        "account_id": account_id,
                        "resource_id": row.id,
                        "group_id": row.group_id,
                    }),
                ));
            }
            if row.enabled != row.original_enabled {
                self.queue.push_back(Job::Action(
                    "api_key.set_enabled",
                    json!({
                        "account_id": account_id,
                        "resource_id": row.id,
                        "enabled": row.enabled,
                    }),
                ));
            }
        }
        for row in self
            .rows
            .iter()
            .filter(|row| !row.draft && row.deleted)
            .filter(|row| !self.auto_grouping || preview_ids.contains(row.id.as_str()))
        {
            self.queue.push_back(Job::Action(
                "api_key.delete",
                json!({
                    "account_id": account_id,
                    "resource_id": row.id,
                    "dependency_policy": "delete_models",
                }),
            ));
        }
        if turning_on {
            self.queue.push_back(Job::Action(
                "api_key.set_auto_grouping",
                json!({"account_id": account_id, "enabled": true}),
            ));
        }
        self.queue.push_back(Job::Apply);
    }

    fn can_save(&self) -> bool {
        !self.loading
            && !self.saving
            && !self.confirm_delete
            && !self.confirm_close
            && self.dirty()
            && !self.has_invalid_name()
            && (!self.staged || !self.queue.is_empty())
    }

    fn apply(&mut self, en: bool) {
        self.commit_name_edit();
        if !self.can_save() {
            return;
        }
        self.status = Some((false, if en { "Saving…" } else { "正在保存…" }.to_owned()));
        if self.queue.is_empty() {
            self.build_queue();
        }
        self.saving = true;
        self.close_after_apply = false;
    }

    fn dispatch_next(&mut self, api: &mut Api) {
        if !self.saving || self.current.is_some() {
            return;
        }
        let Some(job) = self.queue.pop_front() else {
            self.saving = false;
            return;
        };
        let id = match &job {
            Job::Action(kind, payload) => api.ipc(
                "dispatch",
                json!({
                    "revision": self.revision,
                    "action": {"domain": DOMAIN, "type": kind, "payload": payload},
                }),
            ),
            Job::Apply => api.ipc(
                "apply",
                json!({"domain": DOMAIN, "revision": self.revision}),
            ),
        };
        self.queue.push_front(job);
        self.current = Some(id);
    }

    fn poll(&mut self, api: &mut Api) {
        self.dispatch_next(api);
        let Some(id) = self.current else {
            return;
        };
        let Some(result) = api.take(id) else {
            return;
        };
        self.current = None;
        let Some(job) = self.queue.pop_front() else {
            self.saving = false;
            return;
        };
        match result {
            Ok(value) => {
                if let Some(revision) = value["revision"].as_u64() {
                    self.revision = revision;
                }
                self.staged = true;
                if matches!(job, Job::Apply) {
                    self.saving = false;
                    self.close_after_apply = value["applied"] == true;
                    if !self.close_after_apply {
                        // The station can report issues even when nothing is pending.
                        // Never replay completed creates or deletes as a fresh batch.
                        let pending = value["pending_operations"].as_u64().unwrap_or(0);
                        if pending > 0 {
                            self.queue.push_front(Job::Apply);
                        }
                        let message = match (pending, api.english()) {
                            (0, true) => "Not fully applied. Reopen to review.".into(),
                            (0, false) => "未全部生效，请重新打开核对。".into(),
                            (n, true) => format!("{n} pending. Retry to finish."),
                            (n, false) => format!("还有 {n} 项待应用，请重试。"),
                        };
                        self.status = Some((true, message));
                    }
                    api.refresh();
                }
            }
            Err(_) => {
                if self.staged {
                    self.queue.push_front(job);
                } else {
                    // Nothing was staged: the next attempt must use any new edits.
                    self.queue.clear();
                }
                self.saving = false;
                self.status = Some((
                    true,
                    if api.english() {
                        "Could not save. Retry or reopen to review."
                    } else {
                        "保存失败，请重试或重新打开核对。"
                    }
                    .into(),
                ));
            }
        }
    }

    fn readable_id(&self) -> Option<&str> {
        self.selected_row()
            .filter(|row| !row.hint.is_empty() && !row.id.is_empty() && !row.draft && !row.deleted)
            .map(|row| row.id.as_str())
    }

    pub(crate) fn conceal(&mut self, api: &mut Api) {
        if let Some(mut access) = self.key.take() {
            access.field.discard_prefilled(api);
        }
    }

    fn access_key(&mut self, api: &mut Api, action: kit::KeyAction) {
        let Some(id) = self.readable_id().map(str::to_owned) else {
            return;
        };
        if self.key.as_ref().is_some_and(|key| key.id != id) {
            self.conceal(api);
        }
        let key = self.key.get_or_insert_with(|| KeyAccess {
            id,
            ..Default::default()
        });
        match action {
            kit::KeyAction::Copy => key.copy = true,
            kit::KeyAction::ToggleVisibility => key.reveal = !key.reveal,
        }
        if key.copy || key.reveal {
            let target = format!("{}:{}", self.account_id, key.id);
            key.field.load(api, "relay_accounts", "api_key", &target);
        } else {
            self.conceal(api);
        }
    }

    fn poll_key(&mut self, ctx: &egui::Context, api: &mut Api) {
        let id = self.readable_id();
        let Some(key) = &self.key else {
            return;
        };
        if Some(key.id.as_str()) != id || self.confirm_close || self.confirm_delete || self.saving {
            self.conceal(api);
            return;
        }
        let Some(key) = &mut self.key else {
            return;
        };
        let failed = key.field.poll(api) == Some(SecretOutcome::Failed);
        if failed || (key.field.loaded() && key.field.value.is_empty()) {
            self.conceal(api);
            self.status = Some((
                true,
                if api.english() {
                    "Could not read key. Retry."
                } else {
                    "无法读取密钥，请重试。"
                }
                .into(),
            ));
        } else if key.field.loaded() && key.copy {
            ctx.copy_text(key.field.value.clone());
            key.copy = false;
            self.status = Some((
                false,
                if api.english() { "Copied" } else { "已复制" }.into(),
            ));
            if !key.reveal {
                self.conceal(api);
            }
        }
    }

    fn key_text(&self) -> &str {
        if self.loading {
            return "";
        }
        let Some(id) = self.readable_id() else {
            return "";
        };
        match &self.key {
            Some(key) if key.id == id && key.reveal && key.field.loaded() => &key.field.value,
            Some(key) if key.id == id && (key.reveal || key.copy) => "",
            _ => "••••••",
        }
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, api: &mut Api, english: bool) -> bool {
        self.poll(api);
        if self.saving && self.current.is_none() {
            // The reply woke this frame; don't wait for input to run the next job.
            ctx.request_repaint();
        }
        if self.close_after_apply {
            self.conceal(api);
            return true;
        }
        // AppKit opens the panel at 172 + the clamped key-list height, then
        // grows it once to fit the model list floor (287 + rows * 17, max
        // 900).  The initial height stays tied to the station rows the window
        // opened on, so adding a draft never resizes it.
        let stacked = ctx.embed_viewports()
            && crate::providers::viewport::web_dialog_bounds(ctx).x
                < LIST_WIDTH + DETAIL_WIDTH + COLUMN_GAP + INSET * 2.;
        let height = if stacked {
            564.
        } else {
            Self::fitted_height(&self.baseline, &self.rows)
        };
        if (self.last_height - height).abs() > 0.5 {
            self.last_height = height;
            #[cfg(not(target_arch = "wasm32"))]
            ctx.send_viewport_cmd_to(
                egui::ViewportId::from_hash_of(("relay-group-sheet", "relay-group-sheet")),
                egui::ViewportCommand::InnerSize(egui::vec2(WINDOW_WIDTH, height)),
            );
        }
        let mut viewport = ChildViewport::new(
            "relay-group-sheet",
            "relay-group-sheet",
            if english { "Group Manager" } else { "分组" },
            [WINDOW_WIDTH, height],
            [WINDOW_WIDTH, height],
            false,
        );
        // The 583pt width already includes AppKit's 16pt panel inset; draw
        // directly in the window's content coordinates instead of adding a
        // second margin around the columns.
        viewport.margin = [0, 0];
        let deciding = self.confirm_delete;
        let (discard_requested, window_closed) = viewport.show(ctx, |ui, native| {
            let ctx = ui.ctx().clone();
            let mut close_requested = std::mem::take(&mut self.pending_window_close)
                || (native && ctx.input(|input| input.viewport().close_requested()));
            let mut discard_requested = false;
            let window_focused = ctx.input(|i| i.viewport().focused.unwrap_or(i.focused));
            if !window_focused || self.confirm_close || self.confirm_delete {
                self.conceal(api);
            }
            if self.confirm_delete {
                self.delete_question(ui, english, close_requested);
                return false;
            }
            let escape_pressed = !self.confirm_close && !egui::Popup::is_any_open(&ctx)
                && ctx.input(|input| input.key_pressed(egui::Key::Escape));
            let enter_pressed = !self.confirm_close && kit::default_enter(ui);
            if self.confirm_close { ui.disable(); }
            let inset = if stacked { 6. } else { INSET };
            let (full, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::hover());
            let editing = !self.loading && !self.saving && !self.staged && !self.auto_grouping;
            let left = full.left() + inset;
            let trailing = full.right() - inset;
            let content_width = (trailing - left).max(0.);
            let list_right = if stacked { trailing } else { left + LIST_WIDTH };
            let detail_left = if stacked { left } else { list_right + COLUMN_GAP };
            let detail_right = trailing;
            let top = full.top() - if native { 0. } else { 25. };
            let list_top = top + LIST_TOP;
            let footer_center_y = full.bottom() - 24.;
            let list_bottom = if stacked { list_top + 172. } else { footer_center_y - 22. };
            let detail_top = if stacked { list_bottom + 14. } else { list_top };
            let detail_bottom = footer_center_y - if stacked { 76. } else { 22. };
            let regular = egui::FontId::proportional(13.);
            let semibold = crate::semibold_font(crate::UI_FONT_SIZE);
            let mut focus_name_field = false;

            // Embedded dialogs already have a title and close button.
            if native { paint_group_text(
                ui,
                left,
                top + 24.,
                content_width,
                if english { "Group Manager" } else { "分组" },
                &semibold,
                ui.tokens().foreground,
            );
            }
            let account = ellipsize_middle(&self.account_label, &regular, content_width, ui);
            paint_group_text(
                ui,
                left,
                top + 44.,
                content_width,
                &account,
                &regular,
                ui.tokens().muted_foreground,
            );
            if account != self.account_label {
                ui.interact(
                    egui::Rect::from_min_size(
                        egui::pos2(left, top + 36.),
                        egui::vec2(content_width, 16.),
                    ),
                    egui::Id::new("relay-group-account"),
                    egui::Sense::hover(),
                )
                .on_hover_text(&self.account_label);
            }
            let keys_label = if english { "Keys" } else { "密钥" };
            paint_group_text(
                ui,
                left,
                top + 72.,
                list_right - left - 66.,
                keys_label,
                &semibold,
                ui.tokens().foreground,
            );
            if self.loading {
                let title_width = ui
                    .painter()
                    .layout_no_wrap(keys_label.to_owned(), semibold.clone(), ui.tokens().foreground)
                    .size()
                    .x;
                let spinner_rect = egui::Rect::from_center_size(
                    egui::pos2(left + title_width + 12., top + 72.),
                    egui::vec2(12., 12.),
                );
                ui.put(spinner_rect, crate::spinner::Spinner(12.))
                    .on_hover_text(if english {
                        "Reading the station…"
                    } else {
                        "正在读取中转站…"
                    });
            }

            let icon_center_y = top + 72.;
            let add_enabled = editing && !self.groups.is_empty();
            let remove_enabled = editing && !self.selection.selected.is_empty();
            let restore = remove_enabled && self.selected_rows().all(|row| row.deleted);
            let button_rect = |right| egui::Rect::from_center_size(
                egui::pos2(right - kit::TOOL_SIZE / 2., icon_center_y), egui::Vec2::splat(kit::TOOL_SIZE));
            if group_icon_button(ui, button_rect(list_right - 28.), GroupIcon::Add,
                if english { "Add key" } else { "添加密钥" }, add_enabled).clicked() && add_enabled {
                self.add_draft(english);
                focus_name_field = true;
            }
            let remove_label = match (restore, english) {
                (true,true) => "Undo deletion", (true,false) => "撤销删除",
                (false,true) => "Delete key", (false,false) => "删除密钥",
            };
            if group_icon_button(ui, button_rect(list_right), if restore { GroupIcon::Restore } else { GroupIcon::Remove },
                remove_label, remove_enabled).clicked() && remove_enabled {
                self.request_remove_selected();
                self.conceal(api);
                ctx.request_repaint();
            }

            let table_rect = egui::Rect::from_min_max(
                egui::pos2(left, list_top),
                egui::pos2(list_right, list_bottom.max(list_top)),
            );
            if self.confirm_delete { return false; }
            self.key_table(ui, english, table_rect);
            self.poll_key(&ctx, api);

            // Detail column: one aligned row per fact, ending at the list's
            // own bottom edge so the two columns read as one block.
            let selected_detail: Vec<KeyRow> =
                self.selected_rows().cloned().collect();
            let selected_id_set: HashSet<String> =
                selected_detail.iter().map(|row| row.id.clone()).collect();
            let selection_count = selected_detail.len();
            let detail_editable = editing && selection_count > 0 && !selected_detail.iter().any(|row| row.deleted);
            let all_enabled =
                selection_count > 0 && selected_detail.iter().all(|row| row.enabled);
            let all_disabled =
                selection_count > 0 && selected_detail.iter().all(|row| !row.enabled);
            let enabled_state = if all_enabled {
                Some(true)
            } else if all_disabled {
                Some(false)
            } else if selection_count > 0 {
                None
            } else {
                Some(false)
            };
            let (enabled_response, _) = group_checkbox(
                ui,
                egui::pos2(detail_left, detail_top),
                enabled_state,
                if english { "Enable" } else { "启用" },
                detail_editable,
                "relay-group-enabled",
            );
            if enabled_response.clicked() && detail_editable {
                let enabled = !all_enabled;
                for row in self
                    .rows
                    .iter_mut()
                    .filter(|row| selected_id_set.contains(&row.id))
                {
                    row.enabled = enabled;
                }
            }

            let captions = [
                if english { "Key name" } else { "密钥名" },
                if english { "Group" } else { "分组" },
                if english { "Rate" } else { "倍率" },
                if english { "Key value" } else { "密钥值" },
            ];
            let caption_width = captions
                .iter()
                .map(|label| {
                    ui.painter()
                        .layout_no_wrap((*label).to_owned(), regular.clone(), ui.tokens().muted_foreground)
                        .rect
                        .width()
                        .ceil()
                        + 2.
                })
                .fold(44., f32::max);

            let name_label_top = detail_top + 16. + 12.;
            let group_label_top = name_label_top + 16. + 10.;
            let multiplier_label_top = group_label_top + 16. + 10.;
            let value_label_top = multiplier_label_top + 16. + 10.;
            let models_title_top = value_label_top + 16. + 11.;
            let models_list_top = models_title_top + 16. + 6.;
            let field_left = detail_left + caption_width + 8.;
            let field_width = (detail_right - field_left).max(20.);

            paint_group_caption(
                ui,
                detail_left,
                name_label_top + 8.,
                caption_width,
                captions[0],
                &regular,
            );
            let selected_id = self.selected_id().map(str::to_owned);
            let name_editable = detail_editable && selected_id.is_some();
            let mut name = match (&self.name_edit, &selected_id) {
                (Some((id, value)), Some(selected)) if id == selected => value.clone(),
                _ => self
                    .selected_row()
                    .map(|row| row.name.clone())
                    .unwrap_or_default(),
            };
            let name_field_rect = egui::Rect::from_min_size(
                egui::pos2(field_left, name_label_top - 4.),
                egui::vec2(field_width, 24.),
            );
            let name_response = ui
                .scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(name_field_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        crate::settings::native_text_field(
                            ui,
                            "relay-group-name-field",
                            &mut name,
                            field_width,
                            name_editable,
                            "",
                        )
                    },
                )
                .inner;
            name_response.widget_info(|| {
                let mut info = egui::WidgetInfo::text_edit(
                    name_editable,
                    name.as_str(),
                    name.as_str(),
                    "",
                );
                info.label = Some(captions[0].to_owned());
                info
            });
            if focus_name_field && name_editable {
                name_response.request_focus();
                name_response.scroll_to_me(None);
            }
            if name_response.changed()
                && let Some(id) = selected_id.clone()
            {
                self.name_edit = Some((id, name.clone()));
            }
            if name_response.lost_focus() {
                self.commit_name_edit();
            }

            paint_group_caption(
                ui,
                detail_left,
                group_label_top + 8.,
                caption_width,
                captions[1],
                &regular,
            );
            let mut options: Vec<(String, String)> = self
                .groups
                .iter()
                .filter(|group| !text(&group["id"]).is_empty())
                .map(|group| {
                    (
                        text(&group["id"]).to_owned(),
                        Self::group_option_name(group, english),
                    )
                })
                .collect();
            if self.account_type == "newapi" && !self.auto_grouping {
                options.insert(
                    0,
                    (
                        String::new(),
                        Self::ungrouped_label(english).to_owned(),
                    ),
                );
            }
            let uniform_group = selected_detail
                .first()
                .map(|row| row.group_id.clone())
                .filter(|group_id| {
                    selected_detail
                        .iter()
                        .all(|row| row.group_id == *group_id)
                });
            let group_editable = detail_editable && !options.is_empty();
            let picker_rect = egui::Rect::from_min_size(
                egui::pos2(field_left, group_label_top),
                egui::vec2(field_width, 24.),
            );
            if let Some(selected) = group_picker(
                ui,
                picker_rect,
                &options,
                uniform_group.as_deref(),
                group_editable,
            ) {
                let group_name = options
                    .iter()
                    .find(|(id, _)| *id == selected)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| Self::ungrouped_label(english).to_owned());
                for row in self
                    .rows
                    .iter_mut()
                    .filter(|row| selected_id_set.contains(&row.id))
                {
                    row.group_id = selected.clone();
                    row.group_name = group_name.clone();
                }
            }

            paint_group_caption(
                ui,
                detail_left,
                multiplier_label_top + 8.,
                caption_width,
                captions[2],
                &regular,
            );
            let rate = (selection_count == 1)
                .then(|| self.rate(&selected_detail[0], false))
                .unwrap_or_default();
            let rate_text = if rate.is_empty() {
                if english { "None" } else { "无" }.to_owned()
            } else {
                rate
            };
            paint_group_text(
                ui,
                field_left,
                multiplier_label_top + 8.,
                field_width,
                &rate_text,
                &regular,
                ui.tokens().foreground,
            );

            paint_group_caption(
                ui,
                detail_left,
                value_label_top + 8.,
                caption_width,
                captions[3],
                &regular,
            );
            let selected = (selection_count == 1).then(|| &selected_detail[0]);
            let can_read = window_focused && !self.saving && !self.staged && !self.loading && self.readable_id().is_some();
            let shown = self.key.as_ref().is_some_and(|key| key.reveal);
            let can_copy = !self.key.as_ref().is_some_and(|key| key.copy);
            let value_rect = egui::Rect::from_center_size(
                egui::pos2(field_left + field_width / 2., value_label_top + 8.),
                egui::vec2(field_width, crate::form::INPUT_HEIGHT));
            let action = ui.scope_builder(egui::UiBuilder::new().max_rect(value_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)), |ui| {
                let mut value = self.key_text();
                let state = group_secret_value_state(
                    self.loading,
                    self.key.as_ref().is_some_and(|key| {
                        key.field.busy()
                            || (!key.field.loaded() && key.field.error.is_none())
                    }),
                    self.key
                        .as_ref()
                        .is_some_and(|key| key.field.error.is_some()),
                    value,
                    selected.is_some(),
                    selected.is_some_and(|row| !row.hint.is_empty()),
                );
                kit::secret_value_row(
                    ui,
                    ("key-value", &self.account_id, &selected_id),
                    &mut value,
                    field_width,
                    can_read,
                    shown,
                    can_copy,
                    english,
                    state,
                )
                .1
            }).inner;
            if can_read && let Some(action) = action {
                self.access_key(api, action);
                ctx.request_repaint();
            }

            let empty_label = if english { "None" } else { "无" };
            paint_group_text(
                ui,
                detail_left,
                models_title_top + 8.,
                detail_right - detail_left,
                if english {
                    "Model list"
                } else {
                    "模型列表"
                },
                &semibold,
                ui.tokens().foreground,
            );
            let models = selected.filter(|row| !self.loading && row.group_id == row.original_group_id)
                .map(|row| row.models.clone()).unwrap_or_default();
            let models_rect = egui::Rect::from_min_max(
                egui::pos2(detail_left, models_list_top),
                egui::pos2(detail_right, detail_bottom.max(models_list_top)),
            );
            let models_height = (detail_bottom - models_list_top).max(0.);
            if models_height > 0. {
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(models_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0., 0.);
                        crate::scroll::PersistentVertical::new()
                            .id_salt("relay-group-models")
                            .max_height(models_height)
                            .auto_shrink([false, false])
                            .show_rows(ui, MODEL_ROW_HEIGHT, models.len().max(1), |ui, visible| {
                                ui.set_width(models_rect.width());
                                if models.is_empty() {
                                    ui.add_sized(
                                        [models_rect.width(), MODEL_ROW_HEIGHT],
                                        egui::Label::new(
                                            egui::RichText::new(empty_label)
                                                .size(13.)
                                                .color(ui.tokens().muted_foreground),
                                        ),
                                    );
                                } else {
                                    for model in &models[visible] {
                                        ui.add_sized(
                                            [models_rect.width(), MODEL_ROW_HEIGHT],
                                            egui::Label::new(
                                                egui::RichText::new(model)
                                                    .size(13.)
                                                    .color(ui.tokens().foreground),
                                            )
                                            .selectable(true)
                                            .truncate(),
                                        );
                                    }
                                }
                            });
                    },
                );
            }

            // Footer: automatic grouping with its help mark, the result line,
            // then Close and Save and Close anchored to the trailing inset.
            let toggle_top = full.bottom() - if stacked { 86. } else { 32. };
            let auto_enabled = !self.loading && !self.saving && !self.staged;
            let (auto_response, auto_width) = group_checkbox(
                ui,
                egui::pos2(left, toggle_top),
                Some(self.auto_grouping),
                if english {
                    "Automatic grouping"
                } else {
                    "自动分组"
                },
                auto_enabled,
                "relay-group-auto",
            );
            if auto_response.clicked() && auto_enabled {
                self.conceal(api);
                self.toggle_auto(!self.auto_grouping, english);
            }
            let help_rect = egui::Rect::from_min_size(
                egui::pos2(left + auto_width + 4., toggle_top + 8. - kit::TOOL_SIZE / 2.),
                egui::Vec2::splat(kit::TOOL_SIZE),
            );
            let help = if english {
                "When on, this app rearranges the station's keys by group: one key per group, renamed to that group's name."
            } else {
                "开启后，本站按中转站的分组重新整理密钥：每个分组只保留一个密钥，并把密钥重命名为该分组的名称。"
            };
            let help_response = kit::help_at(ui, help_rect, "relay-group-help", english);
            show_help_popup(&help_response, help);

            let apply_label = match (self.staged && !self.saving, english) {
                (true, true) => "Retry",
                (true, false) => "重试",
                (false, true) => "Save and Close",
                (false, false) => "保存并关闭",
            };
            let apply = kit::Button::primary(apply_label).enabled(self.can_save()).busy(self.saving);
            let apply_width = apply.measured_width(ui);
            let apply_rect = egui::Rect::from_center_size(
                egui::pos2(trailing - apply_width / 2., footer_center_y),
                egui::vec2(apply_width, kit::BUTTON_HEIGHT),
            );
            let close = kit::Button::secondary(if english { "Close" } else { "关闭" }).enabled(!self.saving);
            let close_width = close.measured_width(ui);
            let close_rect = egui::Rect::from_center_size(
                egui::pos2(apply_rect.left() - 8. - close_width / 2., footer_center_y),
                egui::vec2(close_width, kit::BUTTON_HEIGHT),
            );

            let status = self
                .status
                .as_ref()
                .map(|(_, status)| status.as_str())
                .unwrap_or_default();
            let status_left = if stacked { left } else { help_rect.right() + 12. };
            let status_right = if stacked { trailing } else { close_rect.left() - 8. };
            let status_center = if stacked { footer_center_y - 31. } else { footer_center_y };
            if !status.is_empty() && status_right > status_left {
                let status_width = status_right - status_left;
                let display = ellipsize(status, &regular, status_width, ui);
                ui.painter().text(
                    egui::pos2(status_left, status_center),
                    egui::Align2::LEFT_CENTER,
                    display,
                    regular.clone(),
                    if self.status.as_ref().is_some_and(|(error, _)| *error) { ui.tokens().destructive } else { ui.tokens().muted_foreground },
                );
                ui.interact(
                    egui::Rect::from_min_size(
                        egui::pos2(status_left, status_center - 8.),
                        egui::vec2(status_width, 16.),
                    ),
                    egui::Id::new("relay-group-footer-status"),
                    egui::Sense::hover(),
                )
                .on_hover_text(status);
            }

            close_requested |= escape_pressed || close.at(ui, close_rect, "relay-group-close").clicked();
            let apply_clicked = apply.at(ui, apply_rect, "relay-group-apply").clicked();
            if (apply_clicked || enter_pressed) && !close_requested && !self.confirm_close && !self.confirm_delete {
                self.apply(english);
            }
            if close_requested && !self.saving {
                self.conceal(api);
                if self.dirty() {
                    self.confirm_close = true;
                } else {
                    discard_requested = true;
                }
            }
            if self.confirm_close {
                let (title, message, confirm) = match (self.staged, english) {
                    (true, true) => (
                        "Close before saving is complete?",
                        "Closing stops this save. It won’t undo changes already staged or applied.",
                        "Close",
                    ),
                    (true, false) => (
                        "保存未完成，仍要关闭？",
                        "关闭会停止本次保存，已暂存或已生效的更改不会撤销。",
                        "关闭",
                    ),
                    (false, true) => (
                        "Discard unsaved changes?",
                        "Closing the group manager discards key changes that were not saved.",
                        "Discard changes",
                    ),
                    (false, false) => (
                        "放弃未保存的更改？",
                        "关闭分组管理会丢弃尚未保存的密钥更改。",
                        "放弃更改",
                    ),
                };
                let result = show_decision_viewport(
                    &ctx,
                    "relay-group-discard",
                    egui::Id::new("relay-group-discard"),
                    title,
                    egui::Vec2::new(360., 146.),
                    |ui, native| {
                        if native {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(title).size(13.).semibold(),
                                )
                                .truncate(),
                            );
                            ui.add_space(11.);
                        }
                        ui.add(egui::Label::new(egui::RichText::new(message).size(13.)).wrap());
                        ui.add_space(11.);
                        decision_buttons(
                            ui,
                            if english { "Cancel" } else { "取消" },
                            confirm,
                            kit::DecisionKind::Destructive,
                        )
                    },
                );
                match result {
                    DecisionResult::Confirm => {
                        self.confirm_close = false;
                        discard_requested = true;
                    }
                    DecisionResult::Cancel => self.confirm_close = false,
                    DecisionResult::Open => {}
                }
            }
            discard_requested
        });
        if discard_requested || window_closed || self.saving {
            self.conceal(api);
        }
        if window_closed && deciding && self.confirm_delete {
            // An embedded dialog's close button is reported after its body ran.
            self.answer_delete(DecisionResult::Cancel);
            ctx.request_repaint();
        }
        if window_closed
            && !deciding
            && !discard_requested
            && !self.confirm_close
            && !self.saving
            && !self.confirm_delete
        {
            self.pending_window_close = true;
            ctx.request_repaint();
        }
        discard_requested
    }

    fn key_table(&mut self, ui: &mut Ui, english: bool, rect: egui::Rect) {
        let order: Vec<_> = self.rows.iter().map(|row| row.id.clone()).collect();
        let mut chosen = None;
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.shrink_clip_rect(rect);
                kit::table_frame(ui, |ui| {
                    let width = rect.width() - 2.;
                    let rate = width.min(72.).min(width * 0.3);
                    let name = ((width - rate) * 0.58).round();
                    let group = width - rate - name;
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                    let labels = if english {
                        ["Key name", "Group", "Rate"]
                    } else {
                        ["密钥名", "分组", "倍率"]
                    };
                    kit::table_header(ui, width, labels.into_iter().zip([name, group, rate]));
                    crate::scroll::PersistentVertical::new()
                        .id_salt("relay-group-key-table")
                        .auto_shrink([false, false])
                        .max_height((rect.height() - HEADER_HEIGHT - 2.).max(0.))
                        .show_rows(ui, ROW_HEIGHT, self.rows.len(), |ui, visible| {
                            if self.selection.keyboard(ui, &order, "relay-keys").is_some() {
                                self.commit_name_edit();
                            }
                            self.selection
                                .reveal_virtual(ui, &order, visible.start, ROW_HEIGHT);
                            for index in visible {
                                let row = &self.rows[index];
                                let selection = self.selection.row_selection(&row.id);
                                let group_name = self.group_label(row, english);
                                let rate_label = self.rate(row, false);
                                let state = match (row.deleted, row.enabled, english) {
                                    (true, _, true) => "Pending deletion",
                                    (true, _, false) => "待删除",
                                    (_, false, true) => "Disabled",
                                    (_, false, false) => "已停用",
                                    _ => "",
                                };
                                let label =
                                    format!("{}  {group_name}  {rate_label}  {state}", row.name);
                                let (rect, response) =
                                    kit::table_row(ui, ROW_HEIGHT, selection, &label);
                                let ink = if row.deleted {
                                    ui.tokens().destructive
                                } else if !row.enabled {
                                    ui.tokens().muted_foreground
                                } else {
                                    ui.tokens().menu_ink(selection.is_selected())
                                };
                                let mut x = rect.left();
                                let mut elided = false;
                                for (text, cell_width) in [
                                    (row.name.as_str(), name),
                                    (&group_name, group),
                                    (&rate_label, rate),
                                ] {
                                    let cell = egui::Rect::from_x_y_ranges(
                                        x + 8.
                                            ..=(x + cell_width - 8.).min(
                                                rect.right() - crate::scroll::SCROLLER_STRIP_WIDTH,
                                            ),
                                        rect.y_range(),
                                    );
                                    elided |= kit::truncated_line(
                                        ui,
                                        cell,
                                        text,
                                        egui::FontId::proportional(crate::UI_FONT_SIZE),
                                        ink,
                                    );
                                    x += cell_width;
                                }
                                if row.deleted {
                                    ui.painter().hline(
                                        rect.shrink(6.).x_range(),
                                        rect.center().y,
                                        egui::Stroke::new(1_f32, ink),
                                    );
                                }
                                if elided || !state.is_empty() {
                                    kit::tooltip(ui, &response, &label);
                                }
                                if self.selection.row(ui, &response, &row.id, "relay-keys") {
                                    chosen = Some((row.id.clone(), table::click_modifiers(ui)));
                                }
                            }
                        });
                });
            },
        );
        if let Some((id, modifiers)) = chosen {
            self.commit_name_edit();
            self.selection.click(&order, &id, modifiers);
        }
    }
}

fn ellipsize(value: &str, font: &egui::FontId, max_width: f32, ui: &Ui) -> String {
    if ui
        .painter()
        .layout_no_wrap(value.to_owned(), font.clone(), ui.tokens().foreground)
        .rect
        .width()
        <= max_width
    {
        return value.to_owned();
    }
    let mut clipped = value.to_owned();
    while clipped.chars().count() > 1 {
        clipped.pop();
        let candidate = format!("{}…", clipped.trim_end());
        if ui
            .painter()
            .layout_no_wrap(candidate.clone(), font.clone(), ui.tokens().foreground)
            .rect
            .width()
            <= max_width
        {
            return candidate;
        }
    }
    "…".to_owned()
}

fn ellipsize_middle(value: &str, font: &egui::FontId, max_width: f32, ui: &Ui) -> String {
    let fits = |candidate: &str| {
        ui.painter()
            .layout_no_wrap(candidate.to_owned(), font.clone(), ui.tokens().foreground)
            .rect
            .width()
            <= max_width
    };
    if fits(value) {
        return value.to_owned();
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 2 {
        return "…".to_owned();
    }
    let mut low = 0;
    let mut high = chars.len() / 2;
    while low < high {
        let middle = (low + high + 1) / 2;
        let candidate = format!(
            "{}…{}",
            chars[..middle].iter().collect::<String>(),
            chars[chars.len() - middle..].iter().collect::<String>()
        );
        if fits(&candidate) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if low == 0 {
        "…".to_owned()
    } else {
        format!(
            "{}…{}",
            chars[..low].iter().collect::<String>(),
            chars[chars.len() - low..].iter().collect::<String>()
        )
    }
}

#[derive(Clone, Copy)]
enum GroupIcon {
    Add,
    Remove,
    Restore,
}

fn paint_group_text(
    ui: &Ui,
    x: f32,
    center_y: f32,
    max_width: f32,
    text: &str,
    font: &egui::FontId,
    color: Color32,
) {
    if max_width <= 0. || text.is_empty() {
        return;
    }
    let display = ellipsize(text, font, max_width, ui);
    if display.is_empty() {
        return;
    }
    ui.painter().text(
        egui::pos2(x, center_y),
        egui::Align2::LEFT_CENTER,
        display,
        font.clone(),
        color,
    );
}

fn paint_group_caption(
    ui: &Ui,
    x: f32,
    center_y: f32,
    width: f32,
    text: &str,
    font: &egui::FontId,
) {
    paint_group_text(
        ui,
        x,
        center_y,
        width,
        text,
        font,
        ui.tokens().muted_foreground,
    );
}

fn group_checkbox(
    ui: &mut Ui,
    min: egui::Pos2,
    state: Option<bool>,
    label: &str,
    enabled: bool,
    id_salt: &'static str,
) -> (egui::Response, f32) {
    let text_color = if enabled {
        ui.tokens().foreground
    } else {
        ui.tokens().ring
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(13.),
        text_color,
    );
    let width = 16. + 6. + galley.size().x;
    let rect = egui::Rect::from_min_size(min, egui::vec2(width, 16.));
    let response = ui.interact(
        rect,
        egui::Id::new((id_salt, min.x.to_bits(), min.y.to_bits())),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let box_rect = egui::Rect::from_min_size(min, egui::vec2(16., 16.));
    match state {
        Some(false) => {
            let fill = if enabled {
                ui.tokens().background
            } else {
                ui.tokens().muted
            };
            let stroke = if enabled {
                ui.tokens().input
            } else {
                ui.tokens().border
            };
            ui.painter().rect(
                box_rect,
                4.,
                fill,
                egui::Stroke::new(1_f32, stroke),
                egui::StrokeKind::Inside,
            );
        }
        Some(true) | None => {
            let fill = if enabled {
                if response.is_pointer_button_down_on() {
                    ui.tokens().primary_pressed()
                } else {
                    ui.tokens().primary
                }
            } else {
                ui.tokens().muted
            };
            ui.painter().rect_filled(box_rect, 4., fill);
            let ink = if enabled {
                ui.tokens().primary_foreground
            } else {
                ui.tokens().ring
            };
            let stroke = egui::Stroke::new(1.8_f32, ink);
            if state == Some(true) {
                ui.painter().line_segment(
                    [
                        egui::pos2(box_rect.left() + 3.8, box_rect.center().y + 0.2),
                        egui::pos2(box_rect.left() + 6.6, box_rect.bottom() - 4.2),
                    ],
                    stroke,
                );
                ui.painter().line_segment(
                    [
                        egui::pos2(box_rect.left() + 6.6, box_rect.bottom() - 4.2),
                        egui::pos2(box_rect.right() - 3.0, box_rect.top() + 4.4),
                    ],
                    stroke,
                );
            } else {
                ui.painter().line_segment(
                    [
                        egui::pos2(box_rect.left() + 4.0, box_rect.center().y),
                        egui::pos2(box_rect.right() - 4.0, box_rect.center().y),
                    ],
                    stroke,
                );
            }
        }
    }
    ui.painter().galley(
        egui::pos2(
            box_rect.right() + 6.0,
            box_rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_color,
    );
    if response.has_focus() {
        kit::focus_ring(ui, rect.expand(2.), 4.);
    }
    response.widget_info(|| match state {
        Some(value) => {
            egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, value, label)
        }
        None => egui::WidgetInfo::labeled(egui::WidgetType::Checkbox, enabled, label),
    });
    (response, width)
}

fn group_icon_button(
    ui: &mut Ui,
    rect: egui::Rect,
    icon: GroupIcon,
    label: &str,
    enabled: bool,
) -> egui::Response {
    use shadcn_egui::icons::lucide;
    let glyph = match icon {
        GroupIcon::Add => &lucide::PLUS,
        GroupIcon::Remove => &lucide::MINUS,
        GroupIcon::Restore => &lucide::ROTATE_CCW,
    };
    let salt = match icon {
        GroupIcon::Add => "add",
        GroupIcon::Remove | GroupIcon::Restore => "delete",
    };
    kit::tool_at(ui, rect, ("relay-group", salt), glyph, label, enabled)
}

fn group_picker(
    ui: &mut Ui,
    rect: egui::Rect,
    options: &[(String, String)],
    selected: Option<&str>,
    enabled: bool,
) -> Option<String> {
    let response = ui.interact(
        rect,
        egui::Id::new((
            "relay-group-picker",
            rect.min.x.to_bits(),
            rect.min.y.to_bits(),
        )),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let fill = if !enabled {
        ui.tokens().muted
    } else if response.is_pointer_button_down_on() {
        ui.tokens().control_pressed()
    } else if response.hovered() {
        ui.tokens().control_hover()
    } else {
        ui.tokens().control()
    };
    ui.painter().rect_filled(rect, 5.5, fill);
    let label = selected
        .and_then(|id| options.iter().find(|(option_id, _)| option_id == id))
        .map(|(_, label)| label.as_str())
        .unwrap_or("");
    let ink = if enabled {
        ui.tokens().foreground
    } else {
        ui.tokens().ring
    };
    let caption =
        egui::Rect::from_x_y_ranges(rect.left() + 8. ..=rect.right() - 18., rect.y_range());
    if kit::truncated_line(ui, caption, label, egui::FontId::proportional(13.), ink) {
        kit::tooltip(ui, &response, label);
    }
    if response.has_focus() {
        kit::focus_ring(ui, rect, 5.);
    }
    let cx = rect.right() - 10.;
    let cy = rect.center().y;
    let stroke = egui::Stroke::new(
        1.25_f32,
        if enabled {
            ui.tokens().foreground
        } else {
            ui.tokens().ring
        },
    );
    ui.painter().line_segment(
        [egui::pos2(cx - 2.8, cy - 1.5), egui::pos2(cx, cy - 4.3)],
        stroke,
    );
    ui.painter().line_segment(
        [egui::pos2(cx, cy - 4.3), egui::pos2(cx + 2.8, cy - 1.5)],
        stroke,
    );
    ui.painter().line_segment(
        [egui::pos2(cx - 2.8, cy + 1.5), egui::pos2(cx, cy + 4.3)],
        stroke,
    );
    ui.painter().line_segment(
        [egui::pos2(cx, cy + 4.3), egui::pos2(cx + 2.8, cy + 1.5)],
        stroke,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, enabled, label));
    if !enabled {
        return None;
    }
    let mut picked = None;
    egui::Popup::menu(&response)
        .width(rect.width())
        .gap(2.)
        .show(|ui| {
            ui.set_min_width(rect.width());
            for (id, label) in options {
                if ui
                    .selectable_label(selected == Some(id.as_str()), label)
                    .clicked()
                {
                    picked = Some(id.clone());
                    ui.close();
                }
            }
        });
    picked
}

fn show_help_popup(response: &egui::Response, help: &str) {
    egui::Popup::menu(response).width(300.).show(|ui| {
        ui.label(help);
    });
}

#[cfg(test)]
mod ui_behavior_tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput, pos2};

    fn group_fixture() -> GroupSheet {
        GroupSheet::new(
            &json!({
                "id":"station", "groups":[{"id":"p","name":"Primary","multiplier":0.88}],
                "resources":[
                    {"id":"a","name":"Key A","group_id":"p","key_hint":"configured","linked_model_count":2},
                    {"id":"b","name":"Key B","group_id":"p","key_hint":"configured","linked_model_count":3}
                ]
            }),
            1,
            true,
        )
    }

    #[test]
    fn linked_deletion_waits_for_a_decision_and_can_be_undone() {
        let mut sheet = group_fixture();
        sheet.selection.selected.insert("b".into());
        assert_eq!(sheet.selected_delete_impact(), (2, 5));
        sheet.request_remove_selected();
        sheet.apply(true);
        assert!(sheet.confirm_delete && !sheet.saving && sheet.queue.is_empty());
        sheet.answer_delete(DecisionResult::Cancel);
        assert!(!sheet.dirty() && sheet.rows.iter().all(|r| !r.deleted));
        sheet.request_remove_selected();
        sheet.answer_delete(DecisionResult::Confirm);
        assert!(sheet.dirty() && sheet.rows.iter().all(|r| r.deleted));
        assert!(sheet.queue.is_empty());
        sheet.request_remove_selected();
        assert!(!sheet.confirm_delete && !sheet.dirty());
        sheet.request_remove_selected();
        sheet.answer_delete(DecisionResult::Confirm);
        sheet.apply(true);
        assert_eq!(sheet.queue.iter().filter(|job| matches!(job, Job::Action("api_key.delete", value) if value["dependency_policy"]=="delete_models")).count(), 2);
    }

    #[test]
    fn linked_deletion_ignores_return_and_escape_cancels() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut sheet = group_fixture();
        sheet.request_remove_selected();
        for key in [egui::Key::Enter, egui::Key::Escape] {
            let input = RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(340., 280.),
                )),
                events: vec![Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| sheet.delete_question(ui, true, false));
            assert_eq!(sheet.confirm_delete, key == egui::Key::Enter);
            assert!(sheet.rows.iter().all(|row| !row.deleted));
            assert!(sheet.queue.is_empty() && !sheet.saving);
        }
    }

    #[test]
    fn incomplete_group_apply_never_replays_a_staged_deletion() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://127.0.0.1:9".into(), None, None);
        for pending in [0, 1] {
            let mut sheet = group_fixture();
            sheet.request_remove_selected();
            sheet.answer_delete(DecisionResult::Confirm);
            sheet.apply(true);
            sheet.current = Some(41);
            api.insert_test_reply(41, Ok(json!({"revision": 2})));
            sheet.poll(&mut api);
            assert!(sheet.saving && sheet.staged && !sheet.close_after_apply);
            assert!(matches!(sheet.queue.front(), Some(Job::Apply)));
            sheet.current = Some(42);
            api.insert_test_reply(
                42,
                Ok(json!({"revision": 3, "applied": false,
                "status":"partial", "pending_operations":pending})),
            );
            sheet.poll(&mut api);
            assert!(!sheet.saving && !sheet.close_after_apply);
            assert!(matches!(sheet.status, Some((true, _))));
            assert_eq!(sheet.can_save(), pending > 0);
            assert_eq!(sheet.revision, 3);
            sheet.apply(true);
            if pending == 0 {
                assert!(sheet.queue.is_empty() && !sheet.saving);
            } else {
                assert_eq!(sheet.queue.len(), 1);
                assert!(matches!(sheet.queue.front(), Some(Job::Apply)));
                sheet.current = Some(43);
                api.insert_test_reply(43, Ok(json!({"revision":4,"applied":true})));
                sheet.poll(&mut api);
                assert!(sheet.close_after_apply && !sheet.saving);
            }
        }
    }

    #[test]
    fn retry_after_rejected_first_edit_uses_the_current_name() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://127.0.0.1:9".into(), None, None);
        let mut sheet = group_fixture();
        sheet.name_edit = Some(("a".into(), "First".into()));
        sheet.apply(true);
        sheet.current = Some(44);
        api.insert_test_reply(44, Err("rejected".into()));
        sheet.poll(&mut api);
        assert!(!sheet.staged && sheet.queue.is_empty());
        sheet.name_edit = Some(("a".into(), "Corrected".into()));
        sheet.apply(true);
        assert!(
            matches!(sheet.queue.front(), Some(Job::Action("api_key.update", v)) if v["name"] == "Corrected")
        );
    }

    #[test]
    fn switching_keys_drops_revealed_values_and_cancels_copy() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let mut sheet = group_fixture();
        assert_eq!(sheet.key_text(), "••••••");
        let mut field = SecretField::default();
        field.adopt("fixture".into());
        sheet.key = Some(KeyAccess {
            id: "a".into(),
            field,
            ..Default::default()
        });
        assert_eq!(sheet.key_text(), "••••••");
        sheet.access_key(&mut api, kit::KeyAction::ToggleVisibility);
        assert!(sheet.key_text() == "fixture");
        sheet.access_key(&mut api, kit::KeyAction::Copy);
        sheet.selection.sync("b");
        assert_eq!(sheet.key_text(), "••••••");
        let output = ctx.run_ui(Default::default(), |ui| sheet.poll_key(ui.ctx(), &mut api));
        assert!(output.platform_output.commands.is_empty());
        assert!(sheet.key.is_none());
        sheet.selection.sync("a");
        assert_eq!(sheet.key_text(), "••••••");
    }

    #[test]
    fn revealed_group_key_follows_a_held_selection_in_both_directions() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let mut sheet = group_fixture();
        let value = "start-0123456789-abcdefghij-0123456789-abcdefghij-0123456789-end";
        let mut field = SecretField::default();
        field.adopt(value.into());
        sheet.key = Some(KeyAccess {
            id: "a".into(),
            field,
            reveal: true,
            copy: false,
        });
        let mut time = 0.;
        let mut frame = |events| {
            time += 1. / 60.;
            let out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960., 720.),
                    )),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    sheet.show(ui.ctx(), &mut api, false);
                },
            );
            out.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == value => {
                    Some((t.galley.rect.translate(t.pos.to_vec2()), shape.clip_rect))
                }
                _ => None,
            })
        };
        // Let the embedded viewport settle, then use the actual painted input.
        frame(vec![]);
        frame(vec![]);
        let (start, clip) = frame(vec![]).expect("revealed value");
        assert!(start.width() > 3. * clip.width());
        let press = pos2(clip.left() + 12., start.center().y);
        let pointer = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![Event::PointerMoved(press), pointer(press, true)]);
        let right = pos2(clip.right() + 14., press.y);
        frame(vec![Event::PointerMoved(right)]);
        let selection = || {
            let input = ctx
                .memory(|m| m.focused())
                .expect("the input owns the drag");
            egui::TextEdit::load_state(&ctx, input)
                .unwrap()
                .cursor
                .char_range()
                .unwrap()
        };
        // No further mouse movement: the selection must continue, not just jump once.
        let early = frame(vec![]).unwrap().0;
        let initial = selection();
        assert!(!initial.is_empty());
        for _ in 0..8 {
            frame(vec![]);
        }
        let middle = frame(vec![]).unwrap().0;
        assert_eq!(selection().secondary.index, initial.secondary.index);
        assert!(selection().primary.index > initial.primary.index);
        assert!(
            middle.left() < early.left() - 10.,
            "held drag must move text"
        );
        for _ in 0..80 {
            if selection().primary.index == value.chars().count() {
                break;
            }
            frame(vec![]);
        }
        let end = frame(vec![]).unwrap().0;
        assert_eq!(selection().primary.index, value.chars().count());
        assert!(
            end.right() <= clip.right() + 1.,
            "the tail must be reachable"
        );
        let left = pos2(clip.left() - 14., press.y);
        frame(vec![Event::PointerMoved(left)]);
        for _ in 0..90 {
            if selection().primary.index == 0 {
                break;
            }
            frame(vec![]);
        }
        let back = frame(vec![pointer(left, false)]).unwrap().0;
        assert_eq!(selection().secondary.index, initial.secondary.index);
        assert_eq!(selection().primary.index, 0);
        assert!((back.left() - start.left()).abs() < 1.);
        frame(vec![
            Event::Text("ignored".into()),
            Event::Paste("ignored".into()),
        ]);
        assert_eq!(sheet.key_text(), value);
        assert!(!sheet.dirty());
    }

    #[test]
    fn embedded_group_losing_focus_masks_and_cancels_copy_before_drawing() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let mut sheet = group_fixture();
        let mut field = SecretField::default();
        field.adopt("fixture".into());
        sheet.key = Some(KeyAccess {
            id: "a".into(),
            field,
            reveal: true,
            copy: true,
        });
        let out = ctx.run_ui(
            RawInput {
                focused: false,
                ..Default::default()
            },
            |ui| {
                assert!(!sheet.show(ui.ctx(), &mut api, true));
            },
        );
        assert!(sheet.key.is_none());
        assert!(
            !out.platform_output
                .commands
                .iter()
                .any(|cmd| matches!(cmd, egui::OutputCommand::CopyText(_)))
        );
        assert!(!out.shapes.iter().any(
            |shape| matches!(&shape.shape, egui::Shape::Text(t) if t.galley.text() == "fixture")
        ));
    }

    #[test]
    fn embedded_group_manager_fits_and_browsing_does_not_request_a_key() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        for en in [true, false] {
            for width in [320., 375., 960.] {
                let mut sheet = group_fixture();
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 800.));
                let mut found = false;
                for _ in 0..3 {
                    let out = ctx.run_ui(
                        RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ui| {
                            assert!(!sheet.show(ui.ctx(), &mut api, en));
                        },
                    );
                    for shape in out.shapes {
                        if let egui::Shape::Text(text) = shape.shape {
                            let label = text.galley.text();
                            if label == "••••••" {
                                found = true;
                            }
                            if ["Save and Close", "保存并关闭", "••••••", "Key B"].contains(&label)
                            {
                                let rect = text.galley.rect.translate(text.pos.to_vec2());
                                assert!(
                                    screen
                                        .intersect(shape.clip_rect)
                                        .expand(1.)
                                        .contains_rect(rect),
                                    "{label} {width}: {rect:?} {:?}",
                                    shape.clip_rect
                                );
                            }
                        }
                    }
                }
                assert!(found && sheet.key.is_none(), "{en} {width}");
            }
        }
    }

    #[test]
    fn relay_help_opens_on_click_instead_of_hover() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let rect = egui::Rect::from_min_size(pos2(20., 20.), egui::Vec2::splat(kit::TOOL_SIZE));
        let mut popup_id = None;
        let frame = |ctx: &egui::Context, events: Vec<Event>, popup_id: &mut Option<egui::Id>| {
            let _ = ctx.run(
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        pos2(0., 0.),
                        egui::vec2(120., 90.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let response = kit::help_at(ui, rect, "relay-group-help", true);
                        assert_eq!(response.rect, rect);
                        *popup_id = Some(egui::Popup::default_response_id(&response));
                        show_help_popup(&response, "Help details");
                    });
                },
            );
        };
        frame(
            &ctx,
            vec![Event::PointerMoved(pos2(24., 24.))],
            &mut popup_id,
        );
        let id = popup_id.expect("the help control was rendered");
        assert!(!egui::Popup::is_id_open(&ctx, id));
        frame(
            &ctx,
            vec![
                Event::PointerMoved(pos2(24., 24.)),
                Event::PointerButton {
                    pos: pos2(24., 24.),
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                Event::PointerButton {
                    pos: pos2(24., 24.),
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ],
            &mut popup_id,
        );
        assert!(egui::Popup::is_id_open(&ctx, id));
    }
}
