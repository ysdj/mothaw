use super::{DOMAIN, rows, text};
use crate::Api;
use crate::SemiboldText;
use crate::providers::viewport::ChildViewport;
use crate::settings::{
    DecisionResult, SecretField, SecretOutcome, decision_buttons, show_decision_viewport,
};
use crate::theme::ThemeTokens;
use eframe::egui::{self, Color32, Ui};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use web_time::{SystemTime, UNIX_EPOCH};

#[cfg(target_os = "windows")]
const WINDOW_WIDTH: f32 = 590.;
#[cfg(not(target_os = "windows"))]
const WINDOW_WIDTH: f32 = 583.;
const LIST_WIDTH: f32 = 344.;
const DETAIL_WIDTH: f32 = 189.;
const COLUMN_GAP: f32 = 18.;
const ROW_HEIGHT: f32 = 22.;
const HEADER_HEIGHT: f32 = 24.;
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
            hint: text(&resource["key_hint"]).to_owned(),
        }
    }
}

enum Job {
    Action(&'static str, Value),
    Apply,
}

pub(crate) struct GroupSheet {
    account_label: String,
    account_id: String,
    account_type: String,
    groups: Vec<Value>,
    baseline: Vec<KeyRow>,
    manual_snapshot: Option<Vec<KeyRow>>,
    rows: Vec<KeyRow>,
    selected: Vec<String>,
    selection_anchor: Option<String>,
    table_keyboard: bool,
    name_field_focused: bool,
    name_edit: Option<(String, String)>,
    auto_grouping: bool,
    original_auto_grouping: bool,
    status: Option<(bool, String)>,
    confirm_close: bool,
    saving: bool,
    revision: u64,
    queue: VecDeque<Job>,
    current: Option<u64>,
    close_after_apply: bool,
    pending_window_close: bool,
    secrets: HashMap<String, SecretField>,
    copy_target: Option<String>,
    last_height: f32,
    loading: bool,
}

fn multiplier(group: Option<&Value>) -> String {
    group
        .and_then(|group| group["multiplier"].as_f64())
        .map(|rate| format!("×{rate}"))
        .unwrap_or_default()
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
        let selected: Vec<String> = rows.first().map(|row| row.id.clone()).into_iter().collect();
        let selection_anchor = selected.first().cloned();
        Self {
            account_label: super::account_display_name(account, english),
            account_id: text(&account["id"]).to_owned(),
            account_type: text(&account["type"]).to_owned(),
            groups,
            baseline,
            manual_snapshot: None,
            rows,
            selected,
            selection_anchor,
            table_keyboard: true,
            name_field_focused: false,
            name_edit: None,
            auto_grouping,
            original_auto_grouping: auto_grouping,
            status: None,
            confirm_close: false,
            saving: false,
            revision,
            queue: VecDeque::new(),
            current: None,
            close_after_apply: false,
            pending_window_close: false,
            secrets: HashMap::new(),
            copy_target: None,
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
        (self.selected.len() == 1)
            .then(|| self.selected.first().map(String::as_str))
            .flatten()
    }

    fn has_selection(&self) -> bool {
        !self.selected.is_empty()
    }

    fn selected_row(&self) -> Option<&KeyRow> {
        let id = self.selected_id()?;
        self.rows.iter().find(|row| row.id == id)
    }

    fn selected_rows(&self) -> Vec<&KeyRow> {
        self.rows
            .iter()
            .filter(|row| self.selected.iter().any(|id| id == &row.id))
            .collect()
    }

    fn selected_contains(&self, id: &str) -> bool {
        self.selected.iter().any(|selected| selected == id)
    }

    fn select_ids(&mut self, ids: &[String], anchor: Option<String>) {
        let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        self.selected = self
            .rows
            .iter()
            .filter(|row| wanted.contains(row.id.as_str()))
            .map(|row| row.id.clone())
            .collect();
        self.selection_anchor = anchor
            .filter(|anchor| self.selected.iter().any(|id| id == anchor))
            .or_else(|| self.selected.first().cloned());
    }

    fn select_all(&mut self) {
        let ids: Vec<String> = self.rows.iter().map(|row| row.id.clone()).collect();
        let anchor = self
            .selection_anchor
            .clone()
            .filter(|anchor| ids.iter().any(|id| id == anchor))
            .or_else(|| ids.first().cloned());
        self.selected = ids;
        self.selection_anchor = anchor;
    }

    fn apply_row_click(&mut self, id: String, modifiers: egui::Modifiers) {
        let Some(clicked_index) = self.rows.iter().position(|row| row.id == id) else {
            return;
        };
        if modifiers.shift
            && let Some(anchor) = self.selection_anchor.as_deref()
            && let Some(anchor_index) = self.rows.iter().position(|row| row.id == anchor)
        {
            let selection_anchor = self.selection_anchor.clone();
            let range = anchor_index.min(clicked_index)..=anchor_index.max(clicked_index);
            let range_ids: Vec<String> = range.map(|index| self.rows[index].id.clone()).collect();
            if modifiers.command || modifiers.ctrl {
                let mut combined = self.selected.clone();
                combined.extend(range_ids);
                self.select_ids(&combined, selection_anchor);
            } else {
                self.select_ids(&range_ids, selection_anchor);
            }
        } else if modifiers.command || modifiers.ctrl {
            let anchor = Some(id.clone());
            let mut ids = self.selected.clone();
            if self.selected_contains(&id) {
                ids.retain(|selected| selected != &id);
            } else {
                ids.push(id);
            }
            self.select_ids(&ids, anchor);
        } else {
            self.selected = vec![id.clone()];
            self.selection_anchor = Some(id);
        }
        self.table_keyboard = true;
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
            hint: String::new(),
        });
        self.selected = vec![id.clone()];
        self.selection_anchor = Some(id);
    }

    fn remove_selected(&mut self) {
        self.commit_name_edit();
        if self.selected.is_empty() {
            return;
        }
        let selected_ids: HashSet<String> = self.selected.iter().cloned().collect();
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
        let surviving: Vec<String> = self
            .rows
            .iter()
            .filter(|row| selected_ids.contains(&row.id))
            .map(|row| row.id.clone())
            .collect();
        if surviving.is_empty() {
            let fallback = if self.rows.is_empty() {
                None
            } else {
                self.rows
                    .get(first_index.min(self.rows.len() - 1))
                    .map(|row| row.id.clone())
            };
            self.selected = fallback.iter().cloned().collect();
            self.selection_anchor = fallback;
        } else {
            let anchor = surviving.first().cloned();
            self.select_ids(&surviving, anchor);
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
        let selected: Vec<String> = self
            .rows
            .first()
            .map(|row| row.id.clone())
            .into_iter()
            .collect();
        self.selection_anchor = selected.first().cloned();
        self.selected = selected;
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

    fn apply(&mut self, en: bool) {
        self.commit_name_edit();
        if self.loading || self.saving || !self.dirty() || self.has_invalid_name() {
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
                if matches!(job, Job::Apply) {
                    self.saving = false;
                    self.close_after_apply = true;
                    api.refresh();
                }
            }
            Err(error) => {
                self.queue.push_front(job);
                self.saving = false;
                let _ = error;
                self.status = Some((
                    true,
                    if api.english() {
                        "Changes not applied".to_owned()
                    } else {
                        "更改未生效".to_owned()
                    },
                ));
            }
        }
    }

    fn copy_selected(&mut self, api: &mut Api, ctx: &egui::Context) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if row.hint.is_empty() || row.draft {
            return;
        }
        let id = row.id.clone();
        let target = format!("{}:{}", self.account_id, id);
        if self
            .secrets
            .get(&id)
            .is_some_and(|field| field.error.is_some())
        {
            self.secrets.remove(&id);
        }
        let field = self.secrets.entry(id.clone()).or_default();
        field.load(api, "relay_accounts", "api_key", &target);
        if field.loaded() {
            ctx.copy_text(field.value.clone());
        } else {
            self.copy_target = Some(id);
        }
    }

    fn ensure_selected_secret(&mut self, api: &mut Api) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if row.hint.is_empty() || row.draft || row.id.is_empty() {
            return;
        }
        let id = row.id.clone();
        let target = format!("{}:{}", self.account_id, id);
        let field = self.secrets.entry(id).or_default();
        field.load(api, "relay_accounts", "api_key", &target);
    }

    fn poll_copy(&mut self, ctx: &egui::Context, api: &mut Api) {
        let ids: Vec<String> = self.secrets.keys().cloned().collect();
        let mut copied = None;
        let mut copy_failed = false;
        let mut read_failed = false;
        for id in ids {
            let Some(field) = self.secrets.get_mut(&id) else {
                continue;
            };
            match field.poll(api) {
                Some(SecretOutcome::Loaded) if self.copy_target.as_deref() == Some(&id) => {
                    copied = Some(field.value.clone());
                    self.copy_target = None;
                }
                Some(SecretOutcome::Failed) if self.copy_target.as_deref() == Some(&id) => {
                    self.copy_target = None;
                    copy_failed = true;
                }
                Some(SecretOutcome::Failed) if self.selected_id() == Some(id.as_str()) => {
                    read_failed = true;
                }
                _ => {}
            }
        }
        if let Some(value) = copied {
            ctx.copy_text(value);
        }
        if copy_failed || read_failed {
            self.status = Some((
                true,
                if copy_failed && api.english() {
                    "The operation failed. Try again.".to_owned()
                } else if copy_failed {
                    "操作失败，请重试。".to_owned()
                } else if api.english() {
                    "Temporarily unavailable. Try again later.".to_owned()
                } else {
                    "暂时无法读取，请稍后重试".to_owned()
                },
            ));
        }
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, api: &mut Api, english: bool) -> bool {
        self.poll(api);
        self.ensure_selected_secret(api);
        self.poll_copy(ctx, api);
        if self.close_after_apply {
            return true;
        }
        // AppKit opens the panel at 172 + the clamped key-list height, then
        // grows it once to fit the model list floor (287 + rows * 17, max
        // 900).  The initial height stays tied to the station rows the window
        // opened on, so adding a draft never resizes it.
        let height = Self::fitted_height(&self.baseline, &self.rows);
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
        let (discard_requested, window_closed) = viewport.show(ctx, |ui, native| {
            let ctx = ui.ctx().clone();
            let mut close_requested = std::mem::take(&mut self.pending_window_close)
                || (native && ctx.input(|input| input.viewport().close_requested()));
            let mut discard_requested = false;
            let mut name_field_has_focus = false;
            let confirm_was_open = self.confirm_close;
            let escape_pressed =
                !confirm_was_open && ctx.input(|input| input.key_pressed(egui::Key::Escape));
            let enter_pressed =
                !confirm_was_open && ctx.input(|input| input.key_pressed(egui::Key::Enter));
            let select_all_pressed = !self.name_field_focused
                && self.table_keyboard
                && ctx.input(|input| {
                    (input.modifiers.command || input.modifiers.ctrl)
                        && !input.modifiers.alt
                        && input.key_pressed(egui::Key::A)
                });
            if select_all_pressed {
                self.select_all();
            }

            let full = ui.available_rect_before_wrap();
            let window_focused = ctx.input(|input| input.viewport().focused.unwrap_or(true));
            let editing = !self.loading && !self.saving && !self.auto_grouping;
            let left = full.left() + INSET;
            let trailing = full.right() - INSET;
            let content_width = (trailing - left).max(0.);
            let list_right = left + LIST_WIDTH;
            let detail_left = list_right + COLUMN_GAP;
            let detail_right = detail_left + DETAIL_WIDTH;
            let top = full.top();
            let list_top = top + LIST_TOP;
            let footer_center_y = full.bottom() - 24.;
            let list_bottom = footer_center_y - 22.;
            let regular = egui::FontId::proportional(13.);
            let semibold = crate::semibold_font(crate::UI_FONT_SIZE);
            let mut focus_name_field = false;

            // Header: title, station account, and the key list's own title.
            paint_group_text(
                ui,
                left,
                top + 24.,
                content_width,
                if english { "Group Manager" } else { "分组" },
                &semibold,
                ui.tokens().foreground,
            );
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
                LIST_WIDTH - 60.,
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
            let remove_enabled = editing && self.has_selection();
            let add_rect = egui::Rect::from_min_size(
                egui::pos2(list_right - 22. - 4. - 22., icon_center_y - 10.),
                egui::vec2(22., 20.),
            );
            let remove_rect = egui::Rect::from_min_size(
                egui::pos2(list_right - 22., icon_center_y - 10.),
                egui::vec2(22., 20.),
            );
            if add_enabled
                && group_icon_button(
                    ui,
                    add_rect,
                    GroupIcon::Add,
                    if english { "Add" } else { "添加" },
                    true,
                )
                .clicked()
            {
                self.add_draft(english);
                focus_name_field = true;
            }
            if remove_enabled
                && group_icon_button(
                    ui,
                    remove_rect,
                    GroupIcon::Remove,
                    if english { "Delete" } else { "删除" },
                    true,
                )
                .clicked()
            {
                self.remove_selected();
            }

            let table_rect = egui::Rect::from_min_max(
                egui::pos2(left, list_top),
                egui::pos2(list_right, list_bottom.max(list_top)),
            );
            self.key_table(
                ui,
                english,
                table_rect,
                window_focused,
                focus_name_field,
            );

            // Detail column: one aligned row per fact, ending at the list's
            // own bottom edge so the two columns read as one block.
            let selected_detail: Vec<KeyRow> =
                self.selected_rows().into_iter().cloned().collect();
            let selected_id_set: HashSet<String> =
                selected_detail.iter().map(|row| row.id.clone()).collect();
            let selection_count = selected_detail.len();
            let detail_editable = editing && selection_count > 0;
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
                egui::pos2(detail_left, list_top),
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

            let name_label_top = list_top + 16. + 12.;
            let group_label_top = name_label_top + 16. + 10.;
            let multiplier_label_top = group_label_top + 16. + 10.;
            let value_label_top = multiplier_label_top + 16. + 10.;
            let value_field_top = value_label_top + 1.;
            let models_title_top = value_field_top + 16. + 10.;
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
                name_field_has_focus = true;
            }
            if name_response.has_focus() {
                name_field_has_focus = true;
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
            let can_copy = selected.as_ref().is_some_and(|row| {
                !row.hint.is_empty() && !row.draft && !row.id.is_empty()
            });
            let empty_label = if english { "None" } else { "无" };
            let value_text = match &selected {
                None if selection_count == 0 => empty_label.to_owned(),
                None => String::new(),
                Some(row) if !can_copy => {
                    if row.hint.is_empty() {
                        empty_label.to_owned()
                    } else {
                        String::new()
                    }
                }
                Some(row) => match self.secrets.get(&row.id) {
                    Some(field) if field.loaded() && field.error.is_none() => field.value.clone(),
                    Some(field) if field.error.is_some() => if english {
                        "Temporarily unavailable. Try again later."
                    } else {
                        "暂时无法读取，请稍后重试"
                    }
                    .to_owned(),
                    _ => if english {
                        "Loading keys…"
                    } else {
                        "正在读取密钥…"
                    }
                    .to_owned(),
                },
            };
            let copy_width = 22.;
            let value_width = (detail_right - copy_width - 6. - field_left).max(20.);
            let value_text_rect = egui::Rect::from_min_size(
                egui::pos2(field_left, value_field_top),
                egui::vec2(value_width, 16.),
            );
            let display = ellipsize_middle(&value_text, &regular, value_width, ui);
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(value_text_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(display)
                                .size(13.)
                                .color(ui.tokens().foreground),
                        )
                        .selectable(true)
                        .truncate(),
                    );
                },
            );
            let copy_rect = egui::Rect::from_min_size(
                egui::pos2(detail_right - copy_width, value_field_top - 2.),
                egui::vec2(copy_width, 20.),
            );
            if group_icon_button(
                ui,
                copy_rect,
                GroupIcon::Copy,
                if english { "Copy API key" } else { "复制 API 密钥" },
                can_copy,
            )
            .clicked()
                && can_copy
            {
                self.copy_selected(api, ui.ctx());
            }

            paint_group_text(
                ui,
                detail_left,
                models_title_top + 8.,
                DETAIL_WIDTH,
                if english {
                    "Model list"
                } else {
                    "模型列表"
                },
                &semibold,
                ui.tokens().foreground,
            );
            let secret_failed = selected.as_ref().is_some_and(|row| {
                self.secrets
                    .get(&row.id)
                    .is_some_and(|field| field.error.is_some())
            });
            let mut models = selected
                .as_ref()
                .filter(|row| row.group_id == row.original_group_id)
                .map(|row| row.models.clone())
                .unwrap_or_default();
            if self.loading {
                models = Default::default();
            } else if secret_failed {
                models = std::sync::Arc::new([if english {
                    "Temporarily unavailable. Try again later."
                } else {
                    "暂时无法读取，请稍后重试"
                }
                .to_owned()]);
            }
            let models_rect = egui::Rect::from_min_max(
                egui::pos2(detail_left, models_list_top),
                egui::pos2(detail_right, list_bottom.max(models_list_top)),
            );
            let models_height = (list_bottom - models_list_top).max(0.);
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
            let toggle_top = full.bottom() - 32.;
            let auto_enabled = !self.loading && !self.saving;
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
                self.toggle_auto(!self.auto_grouping, english);
            }
            let help_rect = egui::Rect::from_min_size(
                egui::pos2(left + auto_width + 4., footer_center_y - 8.),
                egui::vec2(16., 16.),
            );
            let help = if english {
                "When on, this app rearranges the station's keys by group: one key per group, renamed to that group's name."
            } else {
                "开启后，本站按中转站的分组重新整理密钥：每个分组只保留一个密钥，并把密钥重命名为该分组的名称。"
            };
            let help_response = help_mark_button(ui, help_rect);
            show_help_popup(&help_response, help);

            let apply_label = if english {
                "Save and Close"
            } else {
                "保存并关闭"
            };
            let apply_width = group_button_width(ui, apply_label);
            let apply_rect = egui::Rect::from_min_size(
                egui::pos2(trailing - apply_width, footer_center_y - 12.),
                egui::vec2(apply_width, 24.),
            );
            let close_label = if english { "Close" } else { "关闭" };
            let close_width = group_button_width(ui, close_label);
            let close_rect = egui::Rect::from_min_size(
                egui::pos2(apply_rect.left() - 8. - close_width, footer_center_y - 12.),
                egui::vec2(close_width, 24.),
            );

            let status = self
                .status
                .as_ref()
                .map(|(_, status)| status.as_str())
                .unwrap_or_default();
            let status_left = help_rect.right() + 12.;
            let status_right = close_rect.left() - 8.;
            if !status.is_empty() && status_right > status_left {
                let status_width = status_right - status_left;
                let display = ellipsize(status, &regular, status_width, ui);
                ui.painter().text(
                    egui::pos2(status_left, footer_center_y),
                    egui::Align2::LEFT_CENTER,
                    display,
                    regular.clone(),
                    ui.tokens().muted_foreground,
                );
                ui.interact(
                    egui::Rect::from_min_size(
                        egui::pos2(status_left, footer_center_y - 8.),
                        egui::vec2(status_width, 16.),
                    ),
                    egui::Id::new("relay-group-footer-status"),
                    egui::Sense::hover(),
                )
                .on_hover_text(status);
            }

            if group_push_button(
                ui,
                close_rect,
                close_label,
                false,
                !self.saving,
                "relay-group-close",
            )
            .clicked()
            {
                close_requested = true;
            }
            let apply_enabled = self.dirty()
                && !self.loading
                && !self.saving
                && !self.has_invalid_name();
            if group_push_button(
                ui,
                apply_rect,
                apply_label,
                true,
                apply_enabled,
                "relay-group-apply",
            )
            .clicked()
                && apply_enabled
            {
                self.apply(english);
            }

            self.name_field_focused = name_field_has_focus;
            if name_field_has_focus {
                self.table_keyboard = false;
            }
            if escape_pressed {
                close_requested = true;
            }
            if enter_pressed && !close_requested {
                self.apply(english);
            }
            if close_requested && !self.saving {
                if self.dirty() {
                    self.confirm_close = true;
                } else {
                    discard_requested = true;
                }
            }
            if self.confirm_close {
                let title = if english {
                    "Discard unsaved changes?"
                } else {
                    "放弃未保存的更改？"
                };
                let message = if english {
                    "Closing the group manager discards key changes that were not saved."
                } else {
                    "关闭分组管理会丢弃尚未保存的密钥更改。"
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
                            if english { "Discard changes" } else { "放弃更改" },
                            false,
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
        if window_closed && !discard_requested && !self.confirm_close && !self.saving {
            self.pending_window_close = true;
            ctx.request_repaint();
        }
        discard_requested
    }

    fn key_table(
        &mut self,
        ui: &mut Ui,
        english: bool,
        rect: egui::Rect,
        _focused: bool,
        scroll_new: bool,
    ) {
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 0., ui.tokens().background);
        painter.rect_stroke(
            rect,
            0.,
            egui::Stroke::new(1_f32, ui.tokens().border),
            egui::StrokeKind::Inside,
        );
        let inner = rect.shrink(1.);
        if inner.width() <= 0. || inner.height() <= 0. {
            return;
        }
        let header_bottom = (inner.top() + HEADER_HEIGHT).min(inner.bottom());
        let header_rect =
            egui::Rect::from_min_max(inner.min, egui::pos2(inner.right(), header_bottom));
        painter.rect_filled(header_rect, 0., ui.tokens().background);
        let columns: [f32; 3] = [160., 110., 74.];
        let labels = [
            if english { "Key name" } else { "密钥名" },
            if english { "Group" } else { "分组" },
            if english { "Rate" } else { "倍率" },
        ];
        let header_font = crate::table_header_font();
        let mut x = inner.left();
        for (index, (label, width)) in labels.iter().zip(columns).enumerate() {
            let remaining = (inner.right() - x - 8.).max(0.);
            let available = (width - 16.).min(remaining).max(0.);
            let display = ellipsize(label, &header_font, available, ui);
            if !display.is_empty() {
                painter.text(
                    egui::pos2(x + 8., header_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    display,
                    header_font.clone(),
                    ui.tokens().foreground,
                );
            }
            if index + 1 < labels.len() {
                let separator_x = x + width;
                if separator_x < inner.right() {
                    painter.vline(
                        separator_x,
                        header_rect.y_range(),
                        egui::Stroke::new(1_f32, ui.tokens().border),
                    );
                }
            }
            x += width;
        }
        painter.hline(
            inner.x_range(),
            header_bottom - 0.5,
            egui::Stroke::new(1_f32, ui.tokens().border),
        );

        let body_rect =
            egui::Rect::from_min_max(egui::pos2(inner.left(), header_bottom), inner.max);
        if body_rect.height() <= 0. {
            return;
        }

        let mut chosen = None;
        let body_clip = body_rect;
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(body_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0., 0.);
                ui.set_clip_rect(body_clip);
                crate::scroll::PersistentVertical::new()
                    .id_salt("relay-group-key-table")
                    .auto_shrink([false, false])
                    .max_height(body_rect.height())
                    .show_rows(ui, ROW_HEIGHT, self.rows.len(), |ui, visible| {
                        ui.set_width(body_rect.width());
                        let font = egui::FontId::proportional(13.);
                        if scroll_new {
                            let bottom = ui.max_rect().top()
                                + (self.rows.len() - visible.start) as f32 * ROW_HEIGHT;
                            ui.scroll_to_rect(
                                egui::Rect::from_x_y_ranges(
                                    ui.max_rect().x_range(),
                                    bottom - ROW_HEIGHT..=bottom,
                                ),
                                Some(egui::Align::BOTTOM),
                            );
                        }
                        for index in visible {
                            let row = &self.rows[index];
                            let (row_rect, response) = ui.allocate_exact_size(
                                egui::vec2(body_rect.width(), ROW_HEIGHT),
                                egui::Sense::click(),
                            );
                            let selected = self.selected_contains(&row.id);
                            let staged = row.deleted || (row.draft && !row.preview);
                            let fill = if selected {
                                ui.tokens().menu_active()
                            } else if response.hovered() {
                                ui.tokens().muted
                            } else {
                                ui.tokens().background
                            };
                            ui.painter().rect_filled(row_rect, 0., fill);
                            ui.painter().hline(
                                row_rect.x_range(),
                                row_rect.bottom() - 0.5,
                                egui::Stroke::new(1_f32, ui.tokens().border),
                            );
                            let ink = if selected {
                                ui.tokens().menu_ink(true)
                            } else if staged {
                                ui.tokens().muted_foreground
                            } else {
                                ui.tokens().foreground
                            };
                            let name = ellipsize(&row.name, &font, (columns[0] - 16.).max(0.), ui);
                            let group = ellipsize(
                                &self.group_label(row, english),
                                &font,
                                (columns[1] - 16.).max(0.),
                                ui,
                            );
                            let rate_x = row_rect.left() + columns[0] + columns[1] + 8.;
                            let rate_room = (row_rect.right() - rate_x - 8.)
                                .min(columns[2] - 16.)
                                .max(0.);
                            let rate = ellipsize(&self.rate(row, false), &font, rate_room, ui);
                            ui.painter().text(
                                egui::pos2(row_rect.left() + 8., row_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                name,
                                font.clone(),
                                ink,
                            );
                            ui.painter().text(
                                egui::pos2(row_rect.left() + columns[0] + 8., row_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                group,
                                font.clone(),
                                ink,
                            );
                            ui.painter().text(
                                egui::pos2(rate_x, row_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                rate,
                                font.clone(),
                                ink,
                            );
                            if response.clicked() {
                                chosen = Some((row.id.clone(), ui.input(|input| input.modifiers)));
                            }
                        }
                    });
            },
        );
        if let Some((chosen, modifiers)) = chosen {
            if self.selected_id() != Some(chosen.as_str()) {
                self.commit_name_edit();
            }
            ui.memory_mut(|memory| memory.stop_text_input());
            self.apply_row_click(chosen, modifiers);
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
    Copy,
}

impl GroupIcon {
    fn id(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Copy => "copy",
        }
    }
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
    let response = ui.interact(
        rect,
        egui::Id::new((
            "relay-group-icon",
            icon.id(),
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
    ui.painter().rect_filled(rect, 5., fill);
    let ink = if enabled {
        ui.tokens().foreground
    } else {
        ui.tokens().ring
    };
    let center = rect.center();
    match icon {
        GroupIcon::Add => {
            let stroke = egui::Stroke::new(1.4_f32, ink);
            ui.painter().line_segment(
                [
                    egui::pos2(center.x - 4.5, center.y),
                    egui::pos2(center.x + 4.5, center.y),
                ],
                stroke,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(center.x, center.y - 4.5),
                    egui::pos2(center.x, center.y + 4.5),
                ],
                stroke,
            );
        }
        GroupIcon::Remove => {
            ui.painter().line_segment(
                [
                    egui::pos2(center.x - 4.5, center.y),
                    egui::pos2(center.x + 4.5, center.y),
                ],
                egui::Stroke::new(1.4_f32, ink),
            );
        }
        GroupIcon::Copy => {
            let front = egui::Rect::from_min_size(
                egui::pos2(center.x - 1.0, center.y - 5.5),
                egui::vec2(7.0, 9.0),
            );
            let back = front.translate(egui::vec2(-3.0, 2.0));
            let stroke = egui::Stroke::new(1.1_f32, ink);
            ui.painter()
                .rect_stroke(back, 1.2, stroke, egui::StrokeKind::Inside);
            ui.painter().rect_filled(front, 1.2, fill);
            ui.painter()
                .rect_stroke(front, 1.2, stroke, egui::StrokeKind::Inside);
        }
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response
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
    ui.painter().text(
        egui::pos2(rect.left() + 8., rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.),
        ink,
    );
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

fn group_button_width(ui: &Ui, label: &str) -> f32 {
    let width = ui
        .painter()
        .layout_no_wrap(
            label.to_owned(),
            egui::FontId::proportional(13.),
            ui.tokens().foreground,
        )
        .size()
        .x;
    width + 24.
}

fn group_push_button(
    ui: &mut Ui,
    rect: egui::Rect,
    label: &str,
    primary: bool,
    enabled: bool,
    id_salt: &'static str,
) -> egui::Response {
    let response = ui.interact(
        rect,
        egui::Id::new((id_salt, rect.min.x.to_bits(), rect.min.y.to_bits())),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let pressed = response.is_pointer_button_down_on();
    let focused = crate::providers::window_focused(ui);
    let (fill, text_color) = if primary {
        if !enabled {
            (ui.tokens().muted, ui.tokens().muted_foreground)
        } else if !focused {
            (ui.tokens().selected_unfocused(), ui.tokens().foreground)
        } else if pressed {
            (
                ui.tokens().primary_pressed(),
                ui.tokens().primary_foreground,
            )
        } else if response.hovered() {
            (ui.tokens().primary_hover(), ui.tokens().primary_foreground)
        } else {
            (ui.tokens().primary, ui.tokens().primary_foreground)
        }
    } else {
        let fill = if !enabled {
            ui.tokens().muted
        } else if pressed {
            ui.tokens().control_pressed()
        } else if response.hovered() {
            ui.tokens().control_hover()
        } else {
            ui.tokens().control()
        };
        let ink = if enabled {
            ui.tokens().foreground
        } else {
            ui.tokens().muted_foreground
        };
        (fill, ink)
    };
    ui.painter().rect_filled(rect, 6., fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(13.),
        text_color,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response
}

fn help_mark_button(ui: &mut Ui, rect: egui::Rect) -> egui::Response {
    let response = ui.interact(
        rect,
        egui::Id::new((
            "relay-group-help",
            rect.min.x.to_bits(),
            rect.min.y.to_bits(),
        )),
        egui::Sense::click(),
    );
    let center = rect.center();
    let ink = if response.hovered() {
        ui.tokens().foreground
    } else {
        ui.tokens().muted_foreground
    };
    ui.painter()
        .circle_stroke(center, 6.4, egui::Stroke::new(1.1_f32, ink));
    ui.painter().text(
        center + egui::vec2(0., -0.4),
        egui::Align2::CENTER_CENTER,
        "?",
        egui::FontId::proportional(9.5),
        ink,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "help"));
    response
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

    #[test]
    fn relay_help_opens_on_click_instead_of_hover() {
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(pos2(20., 20.), egui::vec2(16., 16.));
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
                        let response = help_mark_button(ui, rect);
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
