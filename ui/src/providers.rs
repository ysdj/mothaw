use eframe::egui::{self, Color32, RichText, Vec2};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::Api;
use crate::BoldText;
use crate::SemiboldText;
use crate::relay::{GroupSheet, Relay};
use crate::settings::{SecretField, SecretOutcome};
use crate::theme::{ThemeTokens, Tokens};

#[path = "providers/api_key_dialog.rs"]
mod api_key_dialog;
#[path = "providers/auth_challenge.rs"]
mod auth_challenge;
#[path = "providers/catalog.rs"]
mod catalog;
#[path = "providers/forms.rs"]
mod forms;
#[path = "providers/probe.rs"]
mod probe;
#[path = "providers/projection.rs"]
mod projection;
mod route_inspector;
#[path = "providers/routes.rs"]
mod routes;
mod table;
pub(crate) mod viewport;
#[path = "providers/wizard.rs"]
mod wizard;
use api_key_dialog::{ApiKeyCreateDialog, ApiKeyDialogAction};
use auth_challenge::AuthChallenge;
use forms::{Confirm, Editor};
use probe::ProbePanel;
use wizard::Wizard;

#[derive(Default)]
pub(crate) struct Providers {
    editor: Option<Editor>,
    confirm: Option<Confirm>,
    relay: Relay,
    group: Option<GroupSheet>,
    group_refresh: Option<(u64, String)>,
    pending_group_account: Option<String>,
    select_after_login: Option<(String, String)>,
    relay_checks: BTreeMap<String, String>,
    relay_resources_requested: BTreeMap<String, String>,
    relay_resource_requests: Vec<(u64, String, String)>,
    relay_restore: Option<(u64, String)>,
    relay_probe_scope: String,
    cleanup_after_delete: Option<String>,
    delete_confirm_account: Option<String>,
    probe: ProbePanel,
    catalog: catalog::Catalog,
    wizard: Wizard,
    search: String,
    pending: Vec<u64>,
    relay_key_delete_dispatch: Option<u64>,
    relay_key_delete_apply: Option<u64>,
    selected_provider: String,
    inspected_provider: String,
    inspector_name: String,
    inspector_endpoint: String,
    inspector_name_dirty: bool,
    inspector_endpoint_dirty: bool,
    selected_model: String,
    selected_models: std::collections::BTreeSet<String>,
    provider_rows: table::Selection,
    model_rows: table::Selection,
    route_rows: table::Selection,
    selected_public: String,
    selected_key: String,
    selected_account: String,
    integration_status: Option<Value>,
    integration_status_provider: String,
    integration_models: Option<Value>,
    integration_models_provider: String,
    integration_models_pending: Option<(u64, String)>,
    integration_requests: Vec<(u64, String)>,
    auth_statuses: BTreeMap<String, Value>,
    auth_requests: Vec<(u64, String, String)>,
    auth_poll_at: BTreeMap<String, web_time::Instant>,
    api_key_create: Option<ApiKeyCreateDialog>,
    api_key_create_request: Option<u64>,
    auth_challenge: AuthChallenge,
    selected_auth_account: String,
    auth_logout_account: Option<String>,
    speed_pending: Vec<(u64, String, f64)>,
    speed_queue: Vec<(String, String, String)>,
    speed_results: Vec<(String, bool)>,
    speed_readings: BTreeMap<String, (f64, f64)>,
    speed_public: String,
    speed_active: bool,
    speed_failed: bool,
    speed_done: usize,
    speed_total: usize,
    key_secrets: BTreeMap<String, SecretField>,
    key_name_drafts: BTreeMap<String, (String, String)>,
    route_edit: routes::RouteEditState,
    public_edit: routes::PublicEditState,
    public_return_model: String,
    provider_source_model: String,
    provider_source_routes: bool,
    pending_provider: String,
    pending_model_name: String,
    open_provider: bool,
    open_routes: bool,
}

struct RelayAccountCell {
    id: String,
    name: String,
    status: String,
    balance: String,
    alert: bool,
}

#[derive(Clone)]
struct AuthAccountCell {
    reference: String,
    name: String,
    status: String,
    alert: bool,
}

impl Providers {
    pub(crate) fn add_provider(&mut self) {
        self.wizard.open();
    }

    pub(crate) fn open_provider_wizard(&mut self) {
        if !self.wizard.is_open() {
            self.add_provider();
        }
    }

    pub(crate) fn take_open_provider(&mut self) -> bool {
        std::mem::take(&mut self.open_provider)
    }

    pub(crate) fn take_open_routes(&mut self) -> bool {
        std::mem::take(&mut self.open_routes)
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, api: &mut Api, page: &str) {
        let english = api.english();
        self.relay.poll(api);
        self.poll_relay_actions(api, english, page);
        self.probe.poll(api);
        self.catalog.poll(api);
        self.poll_speed(api);
        for (key, field) in &mut self.key_secrets {
            match field.poll(api) {
                Some(SecretOutcome::Staged) => {
                    api.notice(if english { "Saved." } else { "已保存。" });
                    self.key_name_drafts.remove(key);
                }
                Some(SecretOutcome::Failed) => {
                    if let Some(error) = field.error.clone() {
                        api.error(error);
                    }
                }
                _ => {}
            }
        }
        if let Some(outcome) = self.wizard.poll(api) {
            self.selected_provider = outcome.provider.clone();
            self.selected_public.clear();
            self.selected_model.clear();
            self.selected_models.clear();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
            self.catalog.open(&outcome.provider, outcome.service, "");
        }
        if let Some(id) = self.relay_key_delete_dispatch.take() {
            match api.take(id) {
                Some(Ok(result)) => {
                    if let Some(revision) = result["revision"].as_u64() {
                        self.relay_key_delete_apply = Some(api.ipc(
                            "apply",
                            json!({"domain":"relay_accounts","revision":revision}),
                        ));
                    } else {
                        api.error(if english {
                            "Relay key deletion could not be applied."
                        } else {
                            "无法应用中转站密钥删除。"
                        });
                    }
                }
                Some(Err(error)) => api.error(error),
                None => self.relay_key_delete_dispatch = Some(id),
            }
        }
        if let Some(id) = self.relay_key_delete_apply.take() {
            match api.take(id) {
                Some(Ok(_)) => api.notice(if english {
                    "Relay key deleted. Linked routes were disabled."
                } else {
                    "中转站密钥已删除，关联线路已停用。"
                }),
                Some(Err(error)) => api.error(error),
                None => self.relay_key_delete_apply = Some(id),
            }
        }
        self.pending.retain(|id| api.take(*id).is_none());
        self.integration_requests.retain(|(id, provider)| {
            if let Some(result) = api.take(*id) {
                match result {
                    Ok(value) => {
                        let answer = operation_summary(value);
                        if answer["operation"] == "workbuddy_login" {
                            self.integration_status_provider.clear();
                            api.notice(if api.english() {
                                "WorkBuddy was opened. Its account is being re-read."
                            } else {
                                "已打开 WorkBuddy，正在重新读取账号。"
                            });
                        } else {
                            self.integration_status = Some(answer);
                            self.integration_status_provider = provider.clone();
                        }
                    }
                    Err(error) => {
                        self.integration_status_provider = provider.clone();
                        api.error(error);
                    }
                }
                false
            } else {
                true
            }
        });
        if let Some((id, provider)) = self.integration_models_pending.clone()
            && let Some(result) = api.take(id)
        {
            self.integration_models_pending = None;
            match result {
                Ok(value) => {
                    self.integration_models = Some(operation_summary(value));
                    self.integration_models_provider = provider;
                }
                Err(error) => {
                    self.integration_models_provider = provider;
                    api.error(error);
                }
            }
        }
        let mut selected_auth_after_start: Option<String> = None;
        let mut auth_challenge_candidates: Vec<(String, String, Value)> = Vec::new();
        self.auth_requests.retain(|(id, account, method)| {
            if let Some(result) = api.take(*id) {
                match result {
                    Ok(value) => {
                        let summary = operation_summary(value);
                        let returned = text(&summary["account_ref"]).to_owned();
                        let provider = account
                            .split_once('\u{1f}')
                            .map_or(account.as_str(), |(provider, _)| provider)
                            .to_owned();
                        if matches!(
                            method.as_str(),
                            "service_provider.auth_start" | "service_provider.auth_status"
                        ) && summary.get("verification_uri").is_some()
                            && summary.get("user_code").is_some()
                        {
                            let requested = account
                                .split_once('\u{1f}')
                                .map_or(String::new(), |(_, requested)| requested.to_owned());
                            auth_challenge_candidates.push((
                                provider.clone(),
                                if requested.is_empty() {
                                    provider.clone()
                                } else {
                                    requested
                                },
                                summary.clone(),
                            ));
                        }
                        if !returned.is_empty() {
                            self.auth_statuses
                                .insert(auth_status_key(&provider, &returned), summary);
                            if method == "service_provider.auth_start"
                                && provider == self.selected_provider
                            {
                                selected_auth_after_start = Some(returned);
                            }
                        } else {
                            self.auth_statuses.insert(account.clone(), summary);
                        }
                    }
                    Err(error) => api.error(error),
                }
                false
            } else {
                true
            }
        });
        if let Some(reference) = selected_auth_after_start {
            self.selected_auth_account = reference;
        }
        for (provider, account_hint, summary) in auth_challenge_candidates {
            let label = auth_challenge_provider_label(api, &provider);
            if let Some(request) = auth_challenge::request_from_summary(
                &summary,
                &provider,
                &account_hint,
                "openai_login",
                &label,
            ) {
                self.auth_challenge.present(request);
            }
        }
        if let Some(editor) = &mut self.editor
            && editor.poll(api)
        {
            self.editor = None;
        }
        let snapshot = api.snapshot.clone();
        let providers = snapshot["domains"]["providers_models"]["providers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if !self.pending_provider.is_empty()
            && providers
                .iter()
                .any(|provider| text(&provider["id"]) == self.pending_provider)
        {
            self.selected_provider.clone_from(&self.pending_provider);
            self.pending_provider.clear();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }
        if !self.pending_model_name.is_empty()
            && let Some(model) = providers
                .iter()
                .find(|provider| text(&provider["id"]) == self.selected_provider)
                .and_then(|provider| provider["models"].as_array())
                .and_then(|models| {
                    models
                        .iter()
                        .find(|model| text(&model["model_name"]) == self.pending_model_name)
                })
        {
            self.selected_model = text(&model["id"]).to_owned();
            self.selected_models.clear();
            self.selected_models.insert(self.selected_model.clone());
            self.pending_model_name.clear();
        }
        if self.selected_provider.is_empty()
            || !providers
                .iter()
                .any(|provider| text(&provider["id"]) == self.selected_provider)
        {
            self.selected_provider = providers
                .first()
                .map_or_else(String::new, |provider| text(&provider["id"]).to_owned());
        }
        if let Some(provider) = providers
            .iter()
            .find(|provider| text(&provider["id"]) == self.selected_provider)
            && let Some((integration_provider, _status_method, models_method, _)) =
                integration_methods(
                    &self.selected_provider,
                    text(&provider["auth_kind"]),
                    text(&provider["channel"]),
                )
            && self.integration_models_provider != self.selected_provider
            && self.integration_models_pending.is_none()
        {
            let id = api.operation(
                "providers_models",
                models_method,
                json!({"provider":integration_provider}),
            );
            self.integration_models_pending = Some((id, self.selected_provider.clone()));
        }
        match page {
            "providers" => self.provider_workbench(ui, api, providers),
            "models" => self.public_models(ui, api, providers),
            _ => self.routes(ui, api, providers),
        }
        if let Some(mut editor) = self.editor.take()
            && editor.show(ui.ctx(), api)
        {
            self.editor = Some(editor);
        }
        if let Some(mut confirm) = self.confirm.take() {
            let (keep, pending) = confirm.show(ui.ctx(), api);
            if let Some(id) = pending {
                if confirm.action == "provider.relay_key_delete" {
                    self.relay_key_delete_dispatch = Some(id);
                } else if confirm.action == "service_provider.auth_logout" {
                    let account = self.auth_logout_account.clone().unwrap_or_default();
                    self.auth_requests.push((
                        id,
                        auth_status_key(&self.selected_provider, &account),
                        "service_provider.auth_logout".to_owned(),
                    ));
                } else {
                    self.pending.push(id);
                }
            }
            if keep {
                self.confirm = Some(confirm);
            } else {
                if confirm.action == "service_provider.auth_logout" {
                    self.auth_logout_account = None;
                }
                if let Some(account_id) = self.delete_confirm_account.take() {
                    if pending.is_some() {
                        self.cleanup_after_delete = Some(account_id);
                    }
                }
            }
        }
        self.probe.show_overlays(ui.ctx(), api);
        self.catalog.show(ui.ctx(), api);
        if let Some(mut sheet) = self.group.take() {
            if !sheet.show(ui.ctx(), api, english) {
                self.group = Some(sheet);
            }
        }
        if let Some(mut dialog) = self.api_key_create.take() {
            let busy = api.committing || api.busy || self.api_key_create_request.is_some();
            match dialog.show(ui.ctx(), english, busy) {
                ApiKeyDialogAction::None => self.api_key_create = Some(dialog),
                ApiKeyDialogAction::Close => {}
                ApiKeyDialogAction::Create {
                    account_id,
                    name,
                    group_id,
                    enabled,
                } => {
                    let payload = api_key_dialog::api_key_create_payload(
                        &account_id,
                        &name,
                        group_id.as_deref(),
                        enabled,
                    );
                    let id = api.dispatch_apply("relay_accounts", "api_key.create", payload);
                    self.api_key_create_request = Some(id);
                }
            }
        }
        self.relay.show_overlays(ui.ctx(), api);
        if let Some(outcome) = self.wizard.show(ui.ctx(), api) {
            self.selected_provider = outcome.provider.clone();
            self.selected_public.clear();
            self.selected_model.clear();
            self.selected_models.clear();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
            self.catalog.open(&outcome.provider, outcome.service, "");
        }
    }

    /// Renders the dedicated provider-auth challenge windows above every page,
    /// and drains any challenge produced by the provider wizard this frame.
    pub(crate) fn show_auth_challenge(&mut self, ctx: &egui::Context, api: &mut Api) {
        for request in self.wizard.take_auth_challenge_requests() {
            self.auth_challenge.present(request);
        }
        self.auth_challenge.show(ctx, api);
    }

    fn poll_relay_actions(&mut self, api: &mut Api, english: bool, page: &str) {
        if let Some((id, account_id)) = self.group_refresh.take() {
            match api.take(id) {
                Some(Ok(_)) => {
                    self.pending_group_account = Some(account_id);
                    api.refresh();
                }
                Some(Err(error)) => {
                    if let Some(sheet) = self.group.as_mut() {
                        sheet.set_loading(false);
                    }
                    api.error(error);
                }
                None => self.group_refresh = Some((id, account_id)),
            }
        }
        if let Some(id) = self.api_key_create_request.take() {
            match api.take(id) {
                Some(Ok(_)) => api.notice(if english {
                    "The remote API key is created after the automatic save."
                } else {
                    "远端 API 密钥将在自动保存后创建。"
                }),
                Some(Err(error)) => api.error(error),
                None => self.api_key_create_request = Some(id),
            }
        }
        let resource_requests = std::mem::take(&mut self.relay_resource_requests);
        for (id, account_id, key) in resource_requests {
            match api.take(id) {
                Some(Ok(_)) => api.refresh(),
                Some(Err(error)) => {
                    // Keep the reservation for this idle observation: one failed
                    // automatic read must not become a request loop. The pane's
                    // Refresh action remains available for a deliberate retry.
                    self.relay_resources_requested.insert(account_id, key);
                    api.error(error);
                }
                None => self.relay_resource_requests.push((id, account_id, key)),
            }
        }
        if let Some((id, account_id)) = self.relay_restore.take() {
            match api.take(id) {
                Some(Ok(_)) => api.refresh(),
                Some(Err(error)) => api.error(error),
                None => self.relay_restore = Some((id, account_id)),
            }
        }
        if let Some((account_id, username)) = self.relay.take_completed_login() {
            self.select_after_login = Some((account_id, username));
        }
        if let Some(cleanup_id) = self.cleanup_after_delete.clone()
            && !api.loading
            && relay_pending_cleanups(&api.snapshot)
                .iter()
                .any(|(account_id, _, _)| account_id == &cleanup_id)
        {
            self.pending.push(api.dispatch(
                "relay_accounts",
                "credential_cleanup_confirm",
                json!({"id": cleanup_id, "kind": "credentials"}),
            ));
            self.cleanup_after_delete = None;
        }
        if api.loading {
            return;
        }
        if let Some((account_id, username)) = self.select_after_login.clone() {
            let accounts = projection::relay_accounts(&api.snapshot);
            let landed = accounts.iter().find(|account| {
                account.id == account_id || (!username.is_empty() && account.username == username)
            });
            if let Some(account) = landed {
                let id = account.id.clone();
                self.selected_account = id.clone();
                self.select_after_login = None;
                self.relay_resources_requested
                    .insert(id.clone(), "login".into());
                self.pending.push(api.dispatch(
                    "relay_accounts",
                    "resources.refresh",
                    json!({"account_id": id, "force": true}),
                ));
            } else if !account_id.is_empty() && self.select_after_login.is_some() {
                // A new sign-in creates its account in Core before the refreshed
                // snapshot arrives; keep the selection until that snapshot lands.
            }
        }
        if self.group_refresh.is_none()
            && let Some(account_id) = self.pending_group_account.clone()
        {
            if let Some(account) = raw_relay_account(&api.snapshot, &account_id) {
                match text(&account["resource_status"]) {
                    "ready" => {
                        self.pending_group_account = None;
                        if self.group.as_ref().is_some_and(|sheet| !sheet.dirty()) {
                            self.group = Some(GroupSheet::new(
                                account,
                                api.snapshot["revision"].as_u64().unwrap_or_default(),
                                english,
                            ));
                        }
                    }
                    "unavailable" => {
                        self.pending_group_account = None;
                        if let Some(sheet) = self.group.as_mut() {
                            sheet.set_loading(false);
                        }
                        api.error(if english {
                        "API resources could not be loaded. Select Refresh; if the problem continues, sign in again."
                    } else {
                        "无法加载 API 资源。请点击“刷新”；若问题持续，请重新登录。"
                    });
                    }
                    _ => {}
                }
            } else {
                self.pending_group_account = None;
                if let Some(sheet) = self.group.as_mut() {
                    sheet.set_loading(false);
                }
            }
        }
        if page != "providers"
            || api.committing
            || self.confirm.is_some()
            || api.snapshot["drafts"]["relay_accounts"]["dirty"] == true
        {
            return;
        }
        self.auto_probe_relay_accounts(api, english);
    }

    fn auto_probe_relay_accounts(&mut self, api: &mut Api, english: bool) {
        if self.relay_probe_scope != self.selected_provider {
            self.relay_probe_scope.clone_from(&self.selected_provider);
            self.relay_checks.clear();
            self.relay_resources_requested.clear();
        }
        let snapshot = api.snapshot.clone();
        let Some(provider) = snapshot["domains"]["providers_models"]["providers"]
            .as_array()
            .and_then(|providers| {
                providers
                    .iter()
                    .find(|provider| text(&provider["id"]) == self.selected_provider)
            })
        else {
            return;
        };
        let all_accounts = projection::relay_accounts(&snapshot);
        let stations = projection::relay_stations(&snapshot, &all_accounts);
        let station_accounts = projection::provider_accounts(provider, &all_accounts, &stations);
        let raw_accounts: Vec<&Value> = station_accounts
            .iter()
            .filter_map(|account| raw_relay_account(&snapshot, &account.id))
            .collect();
        let mut present = std::collections::BTreeSet::new();
        for raw in &raw_accounts {
            let id = text(&raw["id"]).to_owned();
            if id.is_empty() {
                continue;
            }
            present.insert(id.clone());
            if raw["resource_status"] != "idle" {
                self.relay_resources_requested.remove(&id);
            }
        }
        self.relay_checks.retain(|id, _| present.contains(id));
        self.relay_resources_requested
            .retain(|id, _| present.contains(id));

        let recheck = relay_snapshot_domain(&snapshot)["session_recheck_seconds"]
            .as_f64()
            .filter(|value| *value >= 0.)
            .unwrap_or(60.);
        let mut restore_payload = None;
        for raw in &raw_accounts {
            let id = text(&raw["id"]).to_owned();
            let status = text(&raw["login_status"]);
            let observed = raw["login_observed_seconds_ago"].as_f64();
            let recovery_needed = raw["password_saved"] == true
                && observed.is_some()
                && matches!(status, "signed_out" | "expired");
            let fresh = (status == "signed_in" || (status == "signed_out" && !recovery_needed))
                && observed.is_some_and(|seconds| seconds < recheck);
            let fingerprint = relay_probe_fingerprint(raw);
            if self.relay_checks.get(&id) != Some(&fingerprint) {
                self.relay_checks.insert(id.clone(), fingerprint.clone());
                if !fresh
                    && matches!(status, "unknown" | "expired" | "signed_out")
                    && self.relay_restore.is_none()
                    && !self.relay.login_in_flight()
                {
                    restore_payload = Some(relay_restore_payload(raw, status));
                    break;
                }
            }
        }
        if let Some(payload) = restore_payload {
            let account_id = text(&payload["account_id"]).to_owned();
            let request = api.host("/host/relay/restore", payload);
            self.relay_restore = Some((request, account_id));
            api.context().request_repaint();
            return;
        }
        if self.group_refresh.is_some()
            || self.pending_group_account.is_some()
            || self.relay.login_in_flight()
        {
            return;
        }
        for raw in &raw_accounts {
            let id = text(&raw["id"]);
            if raw["login_status"] == "signed_in"
                && raw["resource_status"] == "idle"
                && !self.relay_resources_requested.contains_key(id)
            {
                self.relay_resources_requested
                    .insert(id.to_owned(), relay_probe_fingerprint(raw));
                let request = api.operation(
                    "relay_accounts",
                    "resources.refresh",
                    json!({"account_id": id, "force": false}),
                );
                self.relay_resource_requests.push((
                    request,
                    id.to_owned(),
                    relay_probe_fingerprint(raw),
                ));
                return;
            }
        }
        if !raw_accounts.is_empty() {
            api.context()
                .request_repaint_after(std::time::Duration::from_millis(600));
        }
        let _ = english;
    }

    fn poll_speed(&mut self, api: &mut Api) {
        self.speed_pending.retain(|(id, model, _)| {
            let Some(reply) = api.take(*id) else {
                return true;
            };
            match reply {
                Ok(result) => {
                    let speed = &result["speed_test"];
                    let valid = valid_speed(speed);
                    let success = valid.is_some();
                    if let Some((rate, first)) = valid {
                        self.speed_readings.insert(model.clone(), (rate, first));
                    }
                    if !success {
                        self.speed_failed = true;
                    }
                    self.speed_results.push((model.clone(), success));
                    self.speed_done += 1;
                }
                Err(error) => {
                    self.speed_failed = true;
                    self.speed_results.push((model.clone(), false));
                    self.speed_done += 1;
                    api.error(error);
                }
            }
            false
        });
        while self.speed_active && self.speed_pending.len() < 3 && !self.speed_queue.is_empty() {
            let (provider, id, public) = self.speed_queue.remove(0);
            let request = api.ipc("probe", json!({"domain":"providers_models","kind":"speed","model_id":id,"provider_id":provider}));
            self.speed_pending.push((request, id, 0.));
            self.speed_public = public;
        }
        if self.speed_active && self.speed_pending.is_empty() && self.speed_queue.is_empty() {
            self.speed_active = false;
        }
    }

    fn provider_row_changed(&mut self, id: String) {
        if !id.is_empty() {
            self.selected_provider = id;
            self.selected_model.clear();
            self.selected_models.clear();
            self.model_rows.clear();
            self.selected_public.clear();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }
    }

    fn model_row_changed(&mut self, id: String) {
        self.selected_model = id;
        self.selected_models.clone_from(&self.model_rows.selected);
        self.provider_source_model.clear();
        self.provider_source_routes = false;
    }

    fn provider_workbench(&mut self, ui: &mut egui::Ui, api: &mut Api, providers: &[Value]) {
        let en = api.english();
        let Some(provider) = providers
            .iter()
            .find(|provider| text(&provider["id"]) == self.selected_provider)
        else {
            self.provider_list(ui, api);
            return;
        };
        let all_accounts = projection::relay_accounts(&api.snapshot);
        let stations = projection::relay_stations(&api.snapshot, &all_accounts);
        let station = projection::provider_station(provider, &stations);
        if self.inspected_provider != self.selected_provider {
            self.inspected_provider.clone_from(&self.selected_provider);
            self.selected_auth_account.clear();
            self.inspector_name = station
                .as_ref()
                .map(|station| station.name.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| text(&provider["display_name"]).to_owned());
            self.inspector_endpoint = station
                .as_ref()
                .map(|station| station.origin.clone())
                .filter(|origin| !origin.is_empty())
                .or_else(|| service_base_url(text(&provider["auth_kind"])).map(str::to_owned))
                .unwrap_or_else(|| text(&provider["endpoint"]).to_owned());
            self.inspector_name_dirty = false;
            self.inspector_endpoint_dirty = false;
        }
        let models = provider["models"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let station_accounts = projection::provider_accounts(provider, &all_accounts, &stations);
        let station_being_removed = station.as_ref().is_some_and(|station| {
            !is_login_provider(provider)
                && !providers.iter().any(|other| {
                    text(&other["id"]) != text(&provider["id"])
                        && provider_reaches_station(other, &stations, station)
                })
        });
        let provider_delete_message = provider_delete_message(
            text(&provider["display_name"]),
            models.len(),
            station_being_removed.then(|| {
                (
                    station
                        .as_ref()
                        .map_or(0, |station| station.account_ids.len()),
                    station_accounts
                        .iter()
                        .map(|account| account.resources.len())
                        .sum(),
                )
            }),
            en,
        );
        let provided_rows = projection::provided_rows(provider, &station_accounts, en);
        let key_choices =
            projection::credential_choices(provider, &provided_rows, &station_accounts, en);
        if !key_choices
            .iter()
            .any(|choice| choice.id == self.selected_key)
        {
            self.selected_key = key_choices
                .first()
                .map_or_else(String::new, |choice| choice.id.clone());
        }
        if !station_accounts
            .iter()
            .any(|account| account.id == self.selected_account)
        {
            self.selected_account = station_accounts
                .first()
                .map(|account| account.id.clone())
                .unwrap_or_default();
        }
        if !models
            .iter()
            .any(|model| text(&model["id"]) == self.selected_model)
            && self.provider_source_model.is_empty()
        {
            // Selecting a provider does not select one of its routes.  Young
            // Router 1 keeps the provider inspector open until a model row is
            // clicked; auto-selecting the first row changed both the highlight
            // and the inspector shown on first open.
            self.selected_model.clear();
        }
        if !self.provider_source_model.is_empty()
            && !models
                .iter()
                .any(|model| text(&model["id"]) == self.provider_source_model)
        {
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }
        self.selected_models
            .retain(|id| models.iter().any(|model| text(&model["id"]) == id.as_str()));
        self.model_rows.sync(&self.selected_model);
        self.provider_rows.sync(&self.selected_provider);
        let busy = api.busy || api.committing;
        let height = (ui.available_height() - 3.).max(300.);
        let width = ui.available_width();
        let stacked = api.is_web() && ui.ctx().content_rect().width() < 1024.;
        let supplier_width = 120.;
        let inspector_width = if stacked { width } else { 320. };
        let list_width = if stacked {
            width
        } else {
            (width - inspector_width - 12.).max(300.)
        };
        let list_height = if stacked {
            (height * 0.46).max(260.)
        } else {
            height
        };
        let inspector_height = if stacked {
            (height - list_height - 12.).max(100.)
        } else {
            height
        };
        let model_width = (list_width - supplier_width - 8.).max(170.);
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
                    self.provider_toolbar(ui, api, "providers", true);
                    ui.add_space(6.);
                    let height = (ui.available_height() - ui.spacing().item_spacing.y).max(180.);
                    ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.;
            ui.allocate_ui_with_layout(Vec2::new(supplier_width,height),egui::Layout::top_down(egui::Align::LEFT),|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(if en{"Providers"}else{"供应商"}).semibold());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.;
                        if !self.selected_provider.is_empty()
                            && native_icon_button(ui, "−", true).clicked()
                        {
                            let action = if is_login_provider(provider) { "service_provider.delete" } else { "provider.delete" };
                            self.confirm=Some(Confirm::new(provider_delete_message.clone(),action,json!({"provider_id":self.selected_provider})));
                        }
                        let base = if en { "New provider" } else { "新建供应商" };
                        if native_icon_button(ui, "+", !busy).clicked()
                        {
                            let name = unique_provider_name(
                                providers
                                    .iter()
                                    .map(|provider| text(&provider["display_name"])),
                                base,
                            );
                            self.pending_provider.clone_from(&name);
                            self.pending.push(api.dispatch_apply(
                                "providers_models",
                                "provider.add",
                                json!({
                                    "provider": {
                                        "name": name,
                                        "models": [],
                                        "enabled": true,
                                    }
                                }),
                            ));
                        }
                    });
                });
                    let table_height = (height - 24. - ui.spacing().item_spacing.y).max(150.);
                ui.add_space(4.);
                table_frame(ui, |ui| {
                    let body_height = (table_height - 26.).max(120.);
                    ui.set_min_width(supplier_width - 2.);
                    ui.set_max_width(supplier_width - 2.);
                    ui.set_min_height(table_height - 2.);
                    ui.spacing_mut().item_spacing.y = 0.;
                    let (header, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.), egui::Sense::hover());
                    ui.painter().text(header.left_center() + Vec2::new(8., 0.), egui::Align2::LEFT_CENTER, if en { "Provider" } else { "供应商" }, crate::table_header_font(), ui.tokens().foreground);
                    ui.painter().hline(header.x_range(), header.bottom(), egui::Stroke::new(1_f32, ui.tokens().border));
                    crate::scroll::PersistentVertical::new().id_salt("provider-workbench-suppliers").auto_shrink([false, false]).min_scrolled_height(body_height).max_height(body_height).show(ui,|ui|{
                        ui.spacing_mut().item_spacing.y = 0.;
                        let rows: Vec<_> = providers.iter().filter(|row| self.matches(&[text(&row["id"]), text(&row["display_name"])])).collect();
                        let ids: Vec<_> = rows.iter().map(|row| text(&row["id"]).to_owned()).collect();
                        if let Some(id) = self.provider_rows.keyboard(ui, &ids, "provider-table") {
                            self.provider_row_changed(id);
                        }
                        for (row, id) in rows.iter().zip(&ids) {
                            let selected = self.provider_rows.selected.contains(id);
                            let (rect,response)=ui.allocate_exact_size(Vec2::new(ui.available_width(),22.),egui::Sense::click());
                            describe_table_row(&response, selected, text(&row["display_name"]));
                            if selected {
                                ui.painter().rect_filled(rect, 0., table_selected_fill(ui));
                            } else if ui.rect_contains_pointer(rect) {
                                ui.painter().rect_filled(rect,0.,ui.tokens().muted);
                            }
                            let alert = row["models"].as_array().is_some_and(|models| models.iter().any(|model| table::needs_attention(model, en)));
                            let ink = table::ink(ui, selected, row["enabled"] == false, alert);
                            table::cell(ui, &response, rect.left()+8., rect.right(), text(&row["display_name"]), ink);
                            if self.provider_rows.row(ui, &response, id, "provider-table") {
                                let next = self.provider_rows.click(&ids, id, table::click_modifiers(ui));
                                self.provider_row_changed(next);
                            }
                        }
                    });
                });
            });
            ui.add_space(8.);
            ui.allocate_ui_with_layout(Vec2::new(model_width,height),egui::Layout::top_down(egui::Align::LEFT),|ui|{
                ui.horizontal(|ui|{
                    ui.label(RichText::new(if en{"Models"}else{"模型"}).semibold());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.selected_model.is_empty()
                            && native_icon_button(ui, "−", true).clicked()
                            && models.iter().any(|model| text(&model["id"]) == self.selected_model)
                        {
                            let selected = self
                                .selected_models
                                .iter()
                                .filter(|id| models.iter().any(|model| text(&model["id"]) == id.as_str()))
                                .cloned()
                                .collect::<Vec<_>>();
                            let targets = if selected.is_empty() { vec![self.selected_model.clone()] } else { selected };
                            self.confirm = Some(delete_models_confirm(&self.selected_provider, &targets, models, en));
                        }
                        if !self.selected_model.is_empty()
                            && native_icon_button(ui, "⧉", !busy).clicked()
                            && models.iter().any(|model| text(&model["id"]) == self.selected_model)
                        {
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "model.duplicate",
                                json!({
                                    "provider_id": self.selected_provider,
                                    "model_id": self.selected_model,
                                }),
                            ));
                        }
                        let base = if en { "New model" } else { "新建模型" };
                        if native_icon_button(ui, "+", !busy).clicked()
                        {
                            let name = unique_model_name(
                                models
                                    .iter()
                                    .map(|model| text(&model["model_name"])),
                                base,
                            );
                            let selected_choice = key_choices
                                .iter()
                                .find(|choice| choice.id == self.selected_key)
                                .or_else(|| key_choices.first());
                            let key_ready = selected_choice
                                .is_some_and(|choice| choice.configured || choice.kind == "relay");
                            let has_keys = !key_choices.is_empty();
                            let mut model_payload = json!({
                                "name": &name,
                                "upstream_model": &name,
                                "enabled": !has_keys || key_ready,
                                "order": 0,
                            });
                            if let Some(choice) = selected_choice
                                && !choice.slot_id.is_empty()
                            {
                                model_payload["provider_key_id"] = json!(choice.slot_id);
                                model_payload["api_key_name"] = json!(choice.name);
                            }
                            self.pending_model_name.clone_from(&name);
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "model.add",
                                json!({
                                    "provider_id": self.selected_provider,
                                    "model": model_payload,
                                }),
                            ));
                        }
                    });
                });
                let table_height = (height - 50. - 2. * ui.spacing().item_spacing.y).max(130.);
                ui.add_space(4.);
                table_frame(ui, |ui| {
                    let body_height = (table_height - 26.).max(120.);
                    ui.set_min_width(model_width - 2.);
                    ui.set_max_width(model_width - 2.);
                    ui.set_min_height(table_height - 2.);
                    ui.spacing_mut().item_spacing.y = 0.;
                    let (header, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.), egui::Sense::hover());
                    let first = header.width() * 0.477;
                    let second = header.width() * 0.342;
                    let header_painter = ui.painter().with_clip_rect(header);
                    let divider_range = egui::Rangef::new(header.top() + 8., header.bottom() - 8.);
                    header_painter.vline(header.left() + first, divider_range, egui::Stroke::new(1_f32, ui.tokens().border));
                    header_painter.vline(header.left() + first + second, divider_range, egui::Stroke::new(1_f32, ui.tokens().border));
                    let titles = match (en, model_width < 300.) {
                        (true, true) => ["Upstream", "Public", "×"],
                        (true, false) => ["Upstream model", "Public model", if model_width < 430. { "×" } else { "Multiplier" }],
                        (false, true) => ["上游", "公开", "×"],
                        (false, false) => ["上游模型", "公开模型", "倍率"],
                    };
                    for (offset, title) in [0., first, first + second].into_iter().zip(titles) {
                        header_painter.text(egui::pos2(header.left() + offset + 8., header.center().y), egui::Align2::LEFT_CENTER, title, crate::table_header_font(), ui.tokens().foreground);
                    }
                    header_painter.hline(header.x_range(), header.bottom(), egui::Stroke::new(1_f32, ui.tokens().border));
                    let integration_models = self.integration_models.clone()
                        .filter(|_| self.integration_models_provider == self.selected_provider);
                    crate::scroll::PersistentVertical::new().id_salt("provider-workbench-models").auto_shrink([false, false]).min_scrolled_height(body_height).max_height(body_height).show(ui,|ui|{
                        ui.spacing_mut().item_spacing.y = 0.;
                        let slots = projection::key_slots(provider);
                        let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
                        let mut positions = std::collections::HashMap::new();
                        for model in models {
                            let upstream=text(&model["upstream_model"]);let public=text(&model["model_name"]);
                            if !self.matches(&[upstream,public]){continue;}
                            let key = projection::model_group_id(model, &slots);
                            let position = *positions.entry(key.clone()).or_insert_with(|| {
                                groups.push((key, Vec::new()));
                                groups.len() - 1
                            });
                            groups[position].1.push(model);
                        }
                        let group_order: Vec<String> = slots.iter()
                            .map(|slot| format!("custom:{}", slot.id))
                            .collect();
                        let group_position = |id: &str| {
                            if id.is_empty() {
                                return Some(0);
                            }
                            group_order
                                .iter()
                                .position(|candidate| candidate == id)
                                .map(|index| index + 1)
                        };
                        groups.sort_by_key(|(id, _)| group_position(id).unwrap_or(usize::MAX));
                        let visible_model_ids = groups
                            .iter()
                            .flat_map(|(_, rows)| {
                                rows.iter().map(|row| text(&row["id"]).to_owned())
                            })
                            .collect::<Vec<_>>();
                        if let Some(id) = self.model_rows.keyboard(ui, &visible_model_ids, "model-table") {
                            self.model_row_changed(id);
                        }
                        let integration = integration_models.as_ref();
                        for (group_id, group_models) in groups {
                            let key = projection::model_group_label(
                                &group_id,
                                provider,
                                &slots,
                                &provided_rows,
                                &station_accounts,
                                en,
                            );
                            let (group_rect, group) = ui.allocate_exact_size(Vec2::new(ui.available_width(),28.),egui::Sense::hover());
                            table::cell(ui, &group, group_rect.left()+8., group_rect.right(), &key, ui.tokens().foreground);
                            for model in group_models {
                                let id = text(&model["id"]);
                                let upstream = text(&model["upstream_model"]);
                                let public = text(&model["model_name"]);
                                let checked = self.model_rows.selected.contains(id);
                                let (rect,response)=ui.allocate_exact_size(Vec2::new(ui.available_width(),22.),egui::Sense::click());
                                if !ui.is_rect_visible(rect) {
                                    self.model_rows.row(ui, &response, id, "model-table");
                                    continue;
                                }
                                if checked {
                                    ui.painter().rect_filled(rect,0.,table_selected_fill(ui));
                                } else if ui.rect_contains_pointer(rect) {
                                ui.painter().rect_filled(rect,0.,ui.tokens().muted);
                                }
                                let secondary = provider["enabled"] == false || !table::model_enabled(model);
                                let row_ink = table::ink(ui, checked, secondary, table::needs_attention(model, en));
                                let upstream_right = rect.left() + first;
                                let public_right = upstream_right + second;
                                let rate = model_rate(model, &slots, &provided_rows, integration).map(rate_text).unwrap_or_default();
                                describe_table_row(&response, checked, format!("{upstream}, {public}, {rate}"));
                                table::cell(ui, &response, rect.left()+24., upstream_right, upstream, row_ink);
                                table::cell(ui, &response, upstream_right+8., public_right, public, row_ink);
                                table::cell(ui, &response, public_right+8., rect.right(), &rate, row_ink);
                                if self.model_rows.row(ui, &response, id, "model-table") {
                                    let next = self.model_rows.click(
                                        &visible_model_ids,
                                        id,
                                        table::click_modifiers(ui),
                                    );
                                    self.model_row_changed(next);
                                }
                            }
                        }
                    });
                });
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let selected_key = key_choices
                        .iter()
                        .find(|choice| choice.id == self.selected_key)
                        .map(|choice| choice.label.clone())
                        .unwrap_or_else(|| {
                            if en { "Default key" } else { "默认密钥" }.to_owned()
                        });
                    let fetch_label = match (en, model_width < 240.) {
                        (true, true) => "Fetch",
                        (true, false) => "Fetch models",
                        (false, true) => "获取",
                        (false, false) => "获取模型",
                    };
                    let fetch_width = (native_tight_button_width(ui, fetch_label) + 16.).max(60.);
                    ui.spacing_mut().item_spacing.x = 0.;
                    native_picker(
                        ui,
                        ("provider-selected-key", self.selected_provider.as_str()),
                        selected_key,
                        (model_width - fetch_width - 12.).clamp(64., 168.),
                        |ui| {
                            for choice in &key_choices {
                                ui.selectable_value(
                                    &mut self.selected_key,
                                    choice.id.clone(),
                                    &choice.label,
                                );
                            }
                        },
                    );
                    ui.add_space(6.);
                    let fetching = self.catalog.fetching();
                    let enabled = busy_action_enabled(
                        fetching,
                        api.busy || api.committing,
                    );
                    if native_action_button(
                        ui,
                        fetch_label,
                        Vec2::new(fetch_width, 20.),
                        enabled,
                        fetching,
                        NativeButtonKind::Secondary,
                    )
                    .clicked()
                        && !fetching
                    {
                        self.catalog.open(
                            text(&provider["id"]),
                            wizard::provider_service_channel(
                                text(&provider["auth_kind"]),
                                text(&provider["channel"]),
                            ),
                            &self.selected_key,
                        );
                    }
                });
                    });
                },
            );
            });
            ui.add_space(12.);
            ui.allocate_ui_with_layout(Vec2::new(inspector_width,inspector_height),egui::Layout::top_down(egui::Align::LEFT),|ui|{
                if let Some(inspected_model) = models.iter().find(|candidate| text(&candidate["id"]) == self.selected_model) {
                    self.route_inspector(ui, api, providers, provider, inspected_model, en, false);
                    return;
                }
                crate::scroll::PersistentVertical::new()
                    .id_salt(("provider-inspector-scroll", self.selected_provider.as_str()))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                ui.set_max_width((inspector_width - 16.).max(240.));
                ui.spacing_mut().item_spacing = Vec2::new(6., 0.);
                let mut return_to_model = String::new();
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 24.),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        if !self.provider_source_model.is_empty()
                            && ui
                                .link(
                                    RichText::new(if en { "Back to model" } else { "返回模型" })
                                        .color(ui.tokens().primary),
                                )
                                .clicked()
                        {
                            return_to_model.clone_from(&self.provider_source_model);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if en {
                                        format!("Provider: {}", text(&provider["display_name"]))
                                    } else {
                                        format!("供应商: {}", text(&provider["display_name"]))
                                    })
                    .color(ui.tokens().muted_foreground),
                                )
                                .truncate(),
                            );
                        });
                    },
                );
                if !return_to_model.is_empty() {
                    let return_to_routes = self.provider_source_routes;
                    self.provider_source_model.clear();
                    self.provider_source_routes = false;
                    self.selected_model.clone_from(&return_to_model);
                    self.selected_models.clear();
                    self.selected_models.insert(return_to_model);
                    if return_to_routes {
                        self.open_routes = true;
                    }
                }
                ui.add_space(6.);
                let (heading_rule, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.), egui::Sense::hover());
                ui.painter().hline(
                    heading_rule.x_range(),
                    heading_rule.center().y,
                    egui::Stroke::new(1_f32, ui.tokens().border),
                );
                ui.add_space(3.);
                let label_width = if en { 104. } else { 88. };
                let mut enabled=provider["enabled"]!=false;
                let was_enabled = enabled;
                ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), 22.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 0.;
                    native_field_label(ui, if en { "Enabled" } else { "启用" }, label_width, 22.);
                    crate::settings::switch(ui, &mut enabled);
                });
                ui.add_space(3.);
                if enabled != was_enabled {
                    self.pending.push(if is_login_provider(provider) {
                        api.dispatch(
                            "providers_models",
                            "service_provider.patch",
                            json!({"provider_id":self.selected_provider,"provider":{"enabled":enabled}}),
                        )
                    } else {
                        api.dispatch(
                            "providers_models",
                            "provider.patch",
                            json!({"provider_id":self.selected_provider,"changes":{"enabled":enabled}}),
                        )
                    });
                }
                ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.;
                        native_field_label(ui, if en { "Provider name" } else { "供应商名称" }, label_width, 26.);
                        let field_width = ui.available_width();
                        let response = native_input(ui, &mut self.inspector_name, field_width, Some("provider-inspector-name"), true);
                        self.inspector_name_dirty |= response.changed();
                        if response.lost_focus() && self.inspector_name_dirty && !self.inspector_name.trim().is_empty() {
                            self.pending.push(if let Some(station) = &station {
                                api.dispatch(
                                    "relay_accounts",
                                    "station.update",
                                    json!({
                                        "id":station.id,
                                        "name":self.inspector_name.trim(),
                                        "origin":self.inspector_endpoint.trim(),
                                        "type":station.kind,
                                    }),
                                )
                            } else if is_login_provider(provider) {
                                api.dispatch(
                                    "providers_models",
                                    "service_provider.patch",
                                    json!({
                                        "provider_id":self.selected_provider,
                                        "provider":{"name":self.inspector_name.trim()},
                                    }),
                                )
                            } else {
                                api.dispatch(
                                    "providers_models",
                                    "provider.patch",
                                    json!({
                                        "provider_id":self.selected_provider,
                                        "changes":{
                                            "name":self.inspector_name.trim(),
                                            "provider_type":"custom",
                                        },
                                    }),
                                )
                            });
                            self.inspector_name_dirty = false;
                        }
                });
                ui.add_space(3.);
                ui.horizontal(|ui| {
                        native_field_label(ui, if en { "Provider type" } else { "供应商类型" }, label_width, 22.);
                        let provider_type = match text(&provider["auth_kind"]) {
                            "workbuddy_login" => "WorkBuddy",
                            "workbuddy_global_login" => "WorkBuddy Global",
                            "our_free_model_login" | "our_free_model" => if text(&provider["channel"]) == "kilo" {
                                "Our Free Model · Kilo"
                            } else {
                                "Our Free Model · OpenCode"
                            },
                            "our_free_model_kilo" => "Our Free Model · Kilo",
                            "openai_login" => if en { "ChatGPT account" } else { "ChatGPT 账号" },
                            _ => if en { "API provider" } else { "API 供应商" },
                        };
                        ui.add(egui::Label::new(provider_type).truncate());
                });
                ui.add_space(3.);
                        let managed_address = text(&provider["auth_kind"]) != "api_key"
                            || text(&provider["endpoint"]).starts_with("os.environ/");
                        if !managed_address {
                            ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.;
                            native_field_label(ui, if en { "Base URL" } else { "基础 URL" }, label_width, 26.);
                            let field_width = ui.available_width();
                            let response = native_input(ui, &mut self.inspector_endpoint, field_width, Some("provider-inspector-base-url"), true);
                            self.inspector_endpoint_dirty |= response.changed();
                            if response.lost_focus() && self.inspector_endpoint_dirty && !self.inspector_endpoint.trim().is_empty() {
                                self.pending.push(if let Some(station) = &station {
                                    api.dispatch(
                                        "relay_accounts",
                                        "station.update",
                                        json!({
                                            "id":station.id,
                                            "name":self.inspector_name.trim(),
                                            "origin":self.inspector_endpoint.trim(),
                                            "type":station.kind,
                                        }),
                                    )
                                } else {
                                    api.dispatch(
                                        "providers_models",
                                        "provider.patch",
                                        json!({
                                            "provider_id":self.selected_provider,
                                            "changes":{
                                                "api_base":self.inspector_endpoint.trim(),
                                                "provider_type":"custom",
                                            },
                                        }),
                                    )
                                });
                                self.inspector_endpoint_dirty = false;
                            }
                            });
                        }
                let auth_kind = text(&provider["auth_kind"]);
                let integration =
                    integration_methods(&self.selected_provider, auth_kind, text(&provider["channel"]));
                if let Some((integration_provider, status_method, models_method, workbuddy)) = integration {
                    if self.integration_status_provider != self.selected_provider
                        && !self.integration_requests.iter().any(|(_, provider)| provider == &self.selected_provider)
                    {
                        let id = api.operation(
                            "providers_models",
                            status_method,
                            json!({"provider":integration_provider}),
                        );
                        self.integration_requests.push((id, self.selected_provider.clone()));
                    }
                    if self.integration_models_provider != self.selected_provider
                        && self.integration_models_pending.is_none()
                    {
                        let id = api.operation(
                            "providers_models",
                            models_method,
                            json!({"provider":integration_provider}),
                        );
                        self.integration_models_pending =
                            Some((id, self.selected_provider.clone()));
                    }
                    ui.add_space(8.);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(if en { "Service account" } else { "服务商关联" }).bold_weight());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if native_icon_button(ui, "↻", true).clicked() {
                                let id = api.operation(
                                    "providers_models",
                                    status_method,
                                    json!({"provider":integration_provider,"refresh":workbuddy}),
                                );
                                self.integration_requests.push((id, self.selected_provider.clone()));
                            }
                        });
                    });
                    let state = self.integration_status.as_ref()
                        .filter(|_| self.integration_status_provider == self.selected_provider)
                        .and_then(|status| status.get("providers"))
                        .and_then(|providers| providers.get(integration_provider));
                    let account_name = state.and_then(|account| account["nickname"].as_str()).unwrap_or_default();
                    let account_domain = state.and_then(|account| account["domain"].as_str()).unwrap_or_default();
                    let signed_in = state.is_some_and(|account| {
                        if workbuddy {
                            account["state"] == "signed-in"
                        } else {
                            account["state"] == "ready"
                        }
                    });
                    ui.horizontal(|ui| {
                        let label = if workbuddy {
                            if en { "Account" } else { "账号" }
                        } else if en {
                            "Runtime"
                        } else {
                            "服务状态"
                        };
                        ui.add_sized(Vec2::new(label_width, 24.), egui::Label::new(label));
                        let account = if signed_in {
                            if workbuddy {
                                [account_name, account_domain].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ")
                            } else {
                                let version = state.and_then(|row| row["version"].as_str()).unwrap_or_default();
                                if version.is_empty() {
                                    if en { "Ready".into() } else { "已就绪".into() }
                                } else if en {
                                    format!("Ready · {version}")
                                } else {
                                    format!("已就绪 · {version}")
                                }
                            }
                        } else if self.integration_status_provider != self.selected_provider {
                            (if en { "Reading account…" } else { "正在读取账号…" }).to_owned()
                        } else if workbuddy {
                            (if en { "Not signed in" } else { "尚未登录" }).to_owned()
                        } else {
                            (if en { "Unavailable" } else { "服务不可用" }).to_owned()
                        };
                        ui.add(egui::Label::new(account).truncate());
                    });
                    if signed_in && workbuddy {
                        let credits = state.and_then(|account| account.get("credits"));
                        let amount = if credits.is_some_and(|value| value["unlimited"] == true) {
                            if en { "Unlimited".to_owned() } else { "不限".to_owned() }
                        } else {
                            credits.and_then(|value| value["total"].as_f64())
                                .map(|value| format!("{value:.0}"))
                                .unwrap_or_else(|| if en { "Unavailable".to_owned() } else { "暂不可用".to_owned() })
                        };
                        ui.horizontal(|ui| {
                            ui.add_sized(Vec2::new(label_width, 24.), egui::Label::new(if en { "Remaining credit" } else { "剩余积分" }));
                            ui.label(amount);
                        });
                    } else if workbuddy
                        && self.integration_status_provider == self.selected_provider
                    {
                        let label = if en {
                            "Open WorkBuddy login"
                        } else {
                            "打开 WorkBuddy 登录"
                        };
                        if native_action_button(
                            ui,
                            label,
                            Vec2::new(native_tight_button_width(ui, label).max(72.), 20.),
                            true,
                            false,
                            NativeButtonKind::Secondary,
                        )
                        .clicked()
                        {
                            let id = api.operation(
                                "providers_models",
                                "workbuddy_login",
                                json!({"provider":integration_provider}),
                            );
                            self.integration_requests
                                .push((id, self.selected_provider.clone()));
                        }
                    }
                    if !workbuddy {
                        ui.horizontal_wrapped(|ui| {
                            let read_label = if en {
                                "Read service models"
                            } else {
                                "读取服务模型"
                            };
                            let fetching = self.catalog.fetching();
                            let enabled = busy_action_enabled(
                                fetching,
                                api.busy || api.committing,
                            );
                            if native_action_button(
                                ui,
                                read_label,
                                Vec2::new(
                                    (native_tight_button_width(ui, read_label) + 16.).max(72.),
                                    20.,
                                ),
                                enabled,
                                fetching,
                                NativeButtonKind::Secondary,
                            )
                            .clicked()
                                && !fetching
                            {
                                self.catalog.open(
                                    &self.selected_provider,
                                    wizard::provider_service_channel(auth_kind, text(&provider["channel"])),
                                    "",
                                );
                            }
                            let refresh_label = if en { "Refresh" } else { "刷新" };
                            if native_action_button(
                                ui,
                                refresh_label,
                                Vec2::new(
                                    native_tight_button_width(ui, refresh_label).max(72.),
                                    20.,
                                ),
                                true,
                                false,
                                NativeButtonKind::Secondary,
                            )
                            .clicked()
                            {
                                let id = api.operation(
                                    "providers_models",
                                    status_method,
                                    json!({"provider":integration_provider}),
                                );
                                self.integration_status_provider.clear();
                                self.integration_requests.push((id, self.selected_provider.clone()));
                            }
                        });
                    }
                }
                if auth_kind == "openai_login" {
                    self.official_accounts_section(ui, api, provider, en);
                }
                ui.add_space(3.);
                let (keys_divider, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.), egui::Sense::hover());
                ui.painter().hline(keys_divider.x_range(), keys_divider.center().y, egui::Stroke::new(1_f32, ui.tokens().border));
                ui.add_space(6.);
                let selected_choice = key_choices
                    .iter()
                    .find(|choice| choice.id == self.selected_key)
                    .cloned();
                let controls_busy = api.committing
                    || api.busy
                    || self.api_key_create_request.is_some()
                    || self.relay_key_delete_dispatch.is_some()
                    || self.relay_key_delete_apply.is_some();
                let create_key_account = api_key_dialog::create_account(
                    selected_choice.as_ref(),
                    &station_accounts,
                );
                ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), 22.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(if en { "Keys" } else { "密钥" }).bold_weight()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.;
                        let can_delete =
                            projection::key_delete_enabled(selected_choice.as_ref(), &station_accounts);
                        let delete_enabled = can_delete && !controls_busy;
                        if can_delete
                            && native_icon_button(ui, "−", delete_enabled).clicked()
                            && let Some(choice) = selected_choice.as_ref()
                        {
                            if choice.kind == "relay" && !choice.id.starts_with("orphan:") {
                                let display_name = projection::api_key_display_name(&choice.name, en);
                                let title = if en {
                                    format!("Delete Relay API key {display_name}?")
                                } else {
                                    format!("删除中转站 API 密钥 {display_name}?")
                                };
                                let linked_count = models
                                    .iter()
                                    .filter(|model| {
                                        !choice.slot_id.is_empty()
                                            && text(&model["provider_key_id"]).trim()
                                                == choice.slot_id
                                    })
                                    .count();
                                let message = if en {
                                    if linked_count == 0 {
                                        "The remote key will be deleted.".to_owned()
                                    } else {
                                        format!("The remote key will be deleted. {linked_count} linked route(s) will be detached and disabled.")
                                    }
                                } else if linked_count == 0 {
                                    "将删除中转站密钥。".to_owned()
                                } else {
                                    format!("将删除中转站密钥，并解除绑定、停用 {linked_count} 条关联线路。")
                                };
                                self.confirm = Some(Confirm::with_details(
                                    title,
                                    message,
                                    if en { "Delete" } else { "删除" }.to_owned(),
                                    if en { "Close" } else { "关闭" }.to_owned(),
                                    true,
                                    "provider.relay_key_delete",
                                    json!({
                                        "provider_id": self.selected_provider,
                                        "source": {
                                            "station_id": choice.station_id,
                                            "account_id": choice.account_id,
                                            "resource_id": choice.resource_id,
                                        },
                                    }),
                                ));
                            } else {
                            let display_name = projection::api_key_display_name(&choice.name, en);
                            let affected_models = models
                                .iter()
                                .filter(|model| {
                                    text(&model["api_key_name"]).trim() == choice.name
                                        || !choice.slot_id.is_empty()
                                            && text(&model["provider_key_id"]).trim()
                                                == choice.slot_id
                                })
                                .enumerate()
                                .map(|(index, model)| {
                                    let public = {
                                        let name = text(&model["model_name"]).trim();
                                        if name.is_empty() {
                                            if en { "Unnamed model" } else { "未命名模型" }
                                        } else {
                                            name
                                        }
                                    };
                                    let upstream = text(&model["upstream_model"]).trim();
                                    let label = if upstream.is_empty() || upstream == public {
                                        public.to_owned()
                                    } else {
                                        format!("{public} ({upstream})")
                                    };
                                    format!("{}. {label}", index + 1)
                                })
                                .collect::<Vec<_>>();
                            let title = if en {
                                format!("Delete API key {display_name}?")
                            } else {
                                format!("删除 API 密钥 {display_name}?")
                            };
                            let message = if affected_models.is_empty() {
                                if en {
                                    "No models use this key.".to_owned()
                                } else {
                                    "没有模型使用此密钥。".to_owned()
                                }
                            } else {
                                let lines = affected_models.join("\n");
                                if en {
                                    format!("The following models will also be deleted:\n{lines}")
                                } else {
                                    format!("将同时删除该密钥下模型:\n{lines}")
                                }
                            };
                            self.confirm = Some(Confirm::with_details(
                                title,
                                message,
                                if en { "Delete" } else { "删除" }.to_owned(),
                                if en { "Close" } else { "关闭" }.to_owned(),
                                true,
                                "provider.key_delete",
                                json!({
                                    "provider_id": self.selected_provider,
                                    "name": choice.name,
                                }),
                            ));
                            }
                        }
                        if native_icon_button(ui, "+", !controls_busy).clicked()
                        {
                            let name = unique_key_name(
                                key_choices
                                    .iter()
                                    .filter(|choice| choice.kind == "independent")
                                    .map(|choice| choice.name.as_str()),
                            );
                            self.pending.push(api.dispatch(
                                "providers_models",
                                "provider.key_add",
                                json!({
                                    "provider_id": self.selected_provider,
                                    "name": name,
                                }),
                            ));
                        }
                        if let Some(account) = create_key_account {
                            let label = if en { "New station key" } else { "新建中转站密钥" };
                            let enabled = !controls_busy;
                            let response = native_compact_button(
                                ui,
                                label,
                                native_tight_button_width(ui, label),
                                enabled,
                                13.,
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    enabled,
                                    if en { "New API key" } else { "新建 API 密钥" },
                                )
                            });
                            if response.clicked() && enabled {
                                let raw = raw_relay_account(&api.snapshot, &account.id);
                                self.api_key_create =
                                    Some(ApiKeyCreateDialog::new(&account.id, raw));
                            }
                        }
                    });
                });
                ui.add_space(6.);
                let custom_choices: Vec<_> = key_choices
                    .iter()
                    .filter(|choice| choice.kind == "independent")
                    .collect();
                let provided_count = key_choices
                    .iter()
                    .filter(|choice| choice.kind == "relay" && !choice.id.starts_with("orphan:"))
                    .count();
                let show_headers = !custom_choices.is_empty() && provided_count > 0;
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.;
                    let list_width = 174.;
                    table_frame(ui, |ui| {
                        ui.set_min_width(list_width - 2.);
                        ui.set_max_width(list_width - 2.);
                        ui.set_min_height(156.);
                        ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                            let (header, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.), egui::Sense::hover());
                            ui.painter().text(header.left_center() + Vec2::new(8., 0.), egui::Align2::LEFT_CENTER, if en { "Key" } else { "密钥" }, crate::table_header_font(), ui.tokens().foreground);
                            ui.painter().hline(header.x_range(), header.bottom(), egui::Stroke::new(1_f32, ui.tokens().border));
                            crate::scroll::PersistentVertical::new().id_salt(("provider-key-list", self.selected_provider.as_str())).max_height(132.).show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 0.;
                                if show_headers {
                                    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.), egui::Sense::hover());
                                    ui.painter().rect_filled(rect, 0., ui.tokens().muted);
                                    ui.painter().with_clip_rect(rect.shrink2(Vec2::new(4., 0.))).text(
                                        rect.left_center() + Vec2::new(5., 0.),
                                        egui::Align2::LEFT_CENTER,
                                        format!(
                                            "{} · {}",
                                            if en { "Custom keys" } else { "自定义密钥" },
                                            custom_choices.len()
                                        ),
                                        egui::FontId::proportional(13.),
                                        ui.tokens().foreground,
                                    );
                                }
                                for choice in &custom_choices {
                                    let label = projection::api_key_display_name(&choice.name, en);
                                    let (rect, response) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), 22.),
                                        egui::Sense::click(),
                                    );
                                    describe_table_row(&response, choice.id == self.selected_key, &label);
                                    if choice.id == self.selected_key {
                                        ui.painter().rect_filled(rect, 0., table_selected_fill(ui));
                                    } else if ui.rect_contains_pointer(rect) {
                                ui.painter().rect_filled(rect,0.,ui.tokens().muted);
                                    }
                                    let indent = if show_headers { 17. } else { 8. };
                                    ui.painter().with_clip_rect(rect.shrink2(Vec2::new(4., 0.))).text(
                                        rect.left_center() + Vec2::new(indent, 0.),
                                        egui::Align2::LEFT_CENTER,
                                        label,
                                        egui::FontId::proportional(13.),
                                        table_selected_ink(ui, choice.id == self.selected_key),
                                    );
                                    if response.clicked() {
                                        self.selected_key = choice.id.clone();
                                    }
                                }
                                for account in &station_accounts {
                                    let account_rows: Vec<_> = key_choices
                                        .iter()
                                        .filter(|choice| {
                                            choice.kind == "relay"
                                                && choice.account_id == account.id
                                                && !choice.id.starts_with("orphan:")
                                        })
                                        .collect();
                                    let orphan_rows: Vec<_> = key_choices
                                        .iter()
                                        .filter(|choice| {
                                            choice.id.starts_with("orphan:")
                                                && choice.account_id == account.id
                                        })
                                        .collect();
                                    if account_rows.is_empty() && orphan_rows.is_empty() {
                                        continue;
                                    }
                                    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.), egui::Sense::hover());
                                    ui.painter().rect_filled(rect, 0., ui.tokens().muted);
                                    ui.painter().with_clip_rect(rect.shrink2(Vec2::new(4., 0.))).text(
                                        rect.left_center() + Vec2::new(5., 0.),
                                        egui::Align2::LEFT_CENTER,
                                        projection::account_display_name(account),
                                        egui::FontId::proportional(13.),
                                        ui.tokens().foreground,
                                    );
                                    for choice in account_rows.into_iter().chain(orphan_rows) {
                                        let (rect, response) = ui.allocate_exact_size(
                                            Vec2::new(ui.available_width(), 22.),
                                            egui::Sense::click(),
                                        );
                                        describe_table_row(&response, choice.id == self.selected_key, &choice.list_label);
                                        if choice.id == self.selected_key {
                                            ui.painter().rect_filled(rect, 0., table_selected_fill(ui));
                                        } else if ui.rect_contains_pointer(rect) {
                                ui.painter().rect_filled(rect,0.,ui.tokens().muted);
                                        }
                                        ui.painter().with_clip_rect(rect.shrink2(Vec2::new(4., 0.))).text(
                                            rect.left_center() + Vec2::new(17., 0.),
                                            egui::Align2::LEFT_CENTER,
                                            &choice.list_label,
                                            egui::FontId::proportional(13.),
                                            table_selected_ink(ui, choice.id == self.selected_key),
                                        );
                                        if response.clicked() {
                                            self.selected_key = choice.id.clone();
                                        }
                                    }
                                }
                            });
                        });
                    });
                    ui.add_space(6.);
                    ui.vertical(|ui| {
                        ui.set_min_width(124.);
                        ui.set_max_width(124.);
                        ui.spacing_mut().item_spacing.y = 5.;
                        if let Some(choice) = selected_choice.as_ref() {
                            let is_independent = choice.kind == "independent";
                            let is_orphan = choice.id.starts_with("orphan:");
                            let account_auto = station_accounts
                                .iter()
                                .find(|account| account.id == choice.account_id)
                                .is_some_and(|account| account.auto_grouping);
                            ui.allocate_ui_with_layout(Vec2::new(124., 22.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(if en { "Key name" } else { "密钥名" }));
                            });
                            if is_independent || (choice.kind == "relay" && !is_orphan && !account_auto) {
                                let (original, draft) = self
                                    .key_name_drafts
                                    .entry(choice.id.clone())
                                    .or_insert_with(|| (choice.name.clone(), choice.name.clone()));
                                if *original != choice.name {
                                    *original = choice.name.clone();
                                    *draft = choice.name.clone();
                                }
                                let input_id = format!("provider-key-name:{}", choice.id);
                                let response = native_input(ui, draft, 124., Some(&input_id), true);
                                if response.lost_focus()
                                    && draft.trim() != choice.name
                                    && !draft.trim().is_empty()
                                {
                                    let next = draft.trim().to_owned();
                                    if is_independent {
                                        self.pending.push(api.dispatch(
                                            "providers_models",
                                            "provider.key_patch",
                                            json!({
                                                "provider_id": self.selected_provider,
                                                "old_name": choice.name,
                                                "name": next,
                                            }),
                                        ));
                                    } else {
                                        self.pending.push(api.dispatch(
                                            "relay_accounts",
                                            "api_key.update",
                                            json!({
                                                "account_id": choice.account_id,
                                                "resource_id": choice.resource_id,
                                                "name": next,
                                            }),
                                        ));
                                    }
                                }
                            } else {
                                let mut readonly = choice.label.clone();
                                native_input(ui, &mut readonly, 124., None, false);
                            }
                            let secret_key = choice.id.clone();
                            let secret = self.key_secrets.entry(secret_key).or_default();
                            if !is_orphan && !choice.managed && choice.configured {
                                secret.load(
                                    api,
                                    &choice.secret_domain,
                                    "api_key",
                                    &choice.secret_target,
                                );
                            }
                            let editable = is_independent;
                            let loaded = secret.loaded();
                            let busy = secret.busy();
                            let copy_in_header = !editable;
                            let copy_enabled = loaded && !busy && !secret.value.is_empty();
                            ui.allocate_ui_with_layout(Vec2::new(124., 22.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(if en { "Key value" } else { "密钥值" }));
                                if copy_in_header {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if native_icon_button_sized(ui, "⧉", copy_enabled, 22.).clicked() {
                                            ui.ctx().copy_text(secret.value.clone());
                                        }
                                    });
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.;
                                let response = if is_orphan {
                                    let mut unavailable = if en {
                                        "Relay account unavailable"
                                    } else {
                                        "中转站账号不可用"
                                    }
                                    .to_owned();
                                    native_input(ui, &mut unavailable, 124., None, false)
                                } else {
                                    let input_id = format!("provider-key-value:{}", choice.id);
                                    crate::settings::native_text_field(
                                        ui,
                                        &input_id,
                                        &mut secret.value,
                                        if editable { 96. } else { 124. },
                                        loaded && editable && !busy,
                                        "",
                                    )
                                };
                                if editable
                                    && secret.changed()
                                    && (response.lost_focus()
                                        || response.has_focus()
                                            && ui.input(|input| {
                                                input.key_pressed(egui::Key::Enter)
                                            }))
                                {
                                    let clear = secret.value.trim().is_empty();
                                    secret.stage(
                                        api,
                                        &choice.secret_domain,
                                        "api_key",
                                        &choice.secret_target,
                                        clear,
                                    );
                                }
                                if editable {
                                    if native_icon_button_sized(ui, "⧉", copy_enabled, 22.).clicked() {
                                        ui.ctx().copy_text(secret.value.clone());
                                    }
                                }
                            });
                            if let Some(error) = &secret.error {
                                ui.colored_label(ui.visuals().error_fg_color, error);
                            }
                        }
                    });
                });
                ui.add_space(4.);
                let (relay_divider, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.), egui::Sense::hover());
                ui.painter().hline(relay_divider.x_range(), relay_divider.center().y, egui::Stroke::new(1_f32, ui.tokens().border));
                ui.add_space(6.);
                if let Some(current_station) = station.as_ref() {
                    let cleanups = relay_pending_cleanups(&api.snapshot);
                    for (account_id, label, kind) in cleanups {
                        ui.horizontal_wrapped(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if en {
                                        format!(
                                            "The account was deleted, but local credentials for {label} still need to be cleared."
                                        )
                                    } else {
                                        format!(
                                            "账号已删除，但仍需清除“{label}”的本机凭据。"
                                        )
                                    })
                                    .size(12.)
                                    .color(ui.tokens().muted_foreground),
                                )
                                .wrap(),
                            );
                            let cleanup_label = if en {
                                "Retry Local Cleanup"
                            } else {
                                "重试清理本机凭据"
                            };
                            if native_action_button(
                                ui,
                                cleanup_label,
                                Vec2::new(
                                    native_tight_button_width(ui, cleanup_label).max(72.),
                                    20.,
                                ),
                                true,
                                false,
                                NativeButtonKind::Secondary,
                            )
                            .clicked()
                            {
                                self.pending.push(api.dispatch(
                                    "relay_accounts",
                                    "credential_cleanup_confirm",
                                    json!({"id": account_id, "kind": kind}),
                                ));
                            }
                        });
                    }
                    ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), 24.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(if en { "Relay links" } else { "中转站关联" }).bold_weight()));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !self.selected_account.is_empty() && native_icon_button_sized(ui, "−", true, 22.)
                                .clicked()
                            {
                                self.confirm_remove_account(api, &station_accounts, en);
                            }
                            if station_accounts.len() < 8
                                && native_icon_button_sized(ui, "+", true, 22.).clicked()
                            {
                                self.start_station_login(api, current_station);
                            }
                        });
                    });
                    ui.add_space(6.);
                    let relay_cells: Vec<_> = station_accounts
                        .iter()
                        .map(|account| {
                            let checking = self
                                .relay_restore
                                .as_ref()
                                .is_some_and(|(_, account_id)| account_id == &account.id);
                            let signing = self.relay.login_account_id() == Some(account.id.as_str());
                            let raw = raw_relay_account(&api.snapshot, &account.id);
                            let alert = account.login_status == "expired"
                                || raw.is_some_and(|raw| !text(&raw["login_failure"]).is_empty());
                            RelayAccountCell {
                                id: account.id.clone(),
                                name: projection::account_display_name(account),
                                status: relay_status_label(account, raw, checking, signing, en),
                                balance: account
                                    .balance
                                    .map(|value| format!("${value:.2}"))
                                    .unwrap_or_else(|| if en { "None".into() } else { "无".into() }),
                                alert,
                            }
                        })
                        .collect();
                    let (account_width, status_width, balance_width) =
                        relay_account_column_widths(&relay_cells, |label| {
                            ui.painter()
                                .layout_no_wrap(
                                    label.to_owned(),
                                    egui::FontId::proportional(13.),
                                    ui.tokens().foreground,
                                )
                                .size()
                                .x
                        });
                    table_frame(ui, |ui| {
                        ui.set_min_width(302.);
                        ui.set_max_width(302.);
                        ui.set_min_height(90.);
                        let (header, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.), egui::Sense::hover());
                        ui.painter().text(header.left_center() + Vec2::new(8., 0.), egui::Align2::LEFT_CENTER, if en { "Account" } else { "账号" }, crate::table_header_font(), ui.tokens().foreground);
                        ui.painter().text(egui::pos2(header.left() + account_width + 8., header.center().y), egui::Align2::LEFT_CENTER, if en { "Status" } else { "状态" }, crate::table_header_font(), ui.tokens().foreground);
                        ui.painter().text(egui::pos2(header.left() + account_width + status_width + 8., header.center().y), egui::Align2::LEFT_CENTER, if en { "Balance" } else { "余额" }, crate::table_header_font(), ui.tokens().foreground);
                        ui.painter().vline(header.left() + account_width, header.y_range(), egui::Stroke::new(1_f32, ui.tokens().border));
                        ui.painter().vline(header.left() + account_width + status_width, header.y_range(), egui::Stroke::new(1_f32, ui.tokens().border));
                        ui.painter().hline(header.x_range(), header.bottom(), egui::Stroke::new(1_f32, ui.tokens().border));
                        if relay_cells.is_empty() {
                            let (empty, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 66.), egui::Sense::hover());
                        ui.painter().text(empty.center(), egui::Align2::CENTER_CENTER, if en { "No accounts connected yet" } else { "还没有连接账号" }, egui::FontId::proportional(12.), ui.tokens().muted_foreground);
                        }
                        for cell in &relay_cells {
                            let selected = cell.id == self.selected_account;
                            let (row_rect, response) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 22.),
                                egui::Sense::click(),
                            );
                            describe_table_row(&response, selected, format!("{}, {}, {}", cell.name, cell.status, cell.balance));
                            if selected {
                                ui.painter()
                                    .rect_filled(row_rect, 0., table_selected_fill(ui));
                            } else if ui.rect_contains_pointer(row_rect) {
                                ui.painter().rect_filled(row_rect,0.,ui.tokens().muted);
                            }
                            let ink = if cell.alert {
                                crate::theme::WARNING
                            } else {
                                table_selected_ink(ui, selected)
                            };
                            ui.painter().with_clip_rect(egui::Rect::from_min_max(egui::pos2(row_rect.left(), row_rect.top()), egui::pos2(row_rect.left() + account_width, row_rect.bottom()))).text(row_rect.left_center() + Vec2::new(8., 0.), egui::Align2::LEFT_CENTER, &cell.name, egui::FontId::proportional(13.), ink);
                            ui.painter().with_clip_rect(egui::Rect::from_min_max(egui::pos2(row_rect.left() + account_width, row_rect.top()), egui::pos2(row_rect.left() + account_width + status_width, row_rect.bottom()))).text(egui::pos2(row_rect.left() + account_width + 8., row_rect.center().y), egui::Align2::LEFT_CENTER, &cell.status, egui::FontId::proportional(13.), ink);
                            ui.painter().with_clip_rect(egui::Rect::from_min_max(egui::pos2(row_rect.left() + account_width + status_width, row_rect.top()), egui::pos2(row_rect.right(), row_rect.bottom()))).text(egui::pos2(row_rect.left() + account_width + status_width + balance_width * 0.5, row_rect.center().y), egui::Align2::CENTER_CENTER, &cell.balance, egui::FontId::proportional(13.), ink);
                            if response.clicked() {
                                self.selected_account.clone_from(&cell.id);
                            }
                        }
                        let used_height = 24. + relay_cells.len() as f32 * 22.;
                        if relay_cells.len() < 3 && !relay_cells.is_empty() {
                            ui.allocate_exact_size(Vec2::new(ui.available_width(), (90. - used_height).max(0.)), egui::Sense::hover());
                        }
                    });
                    if let Some(account) = station_accounts
                        .iter()
                        .find(|account| account.id == self.selected_account)
                    {
                        let signed = matches!(
                            account.login_status.as_str(),
                            "signed_in" | "logged_in" | "ready"
                        );
                        let checking = self
                            .relay_restore
                            .as_ref()
                            .is_some_and(|(_, account_id)| account_id == &account.id);
                        let signing = self.relay.login_account_id() == Some(account.id.as_str());
                        let raw = raw_relay_account(&api.snapshot, &account.id).cloned();
                        let row_width = ui.available_width();
                        let account_label = if en { "Account" } else { "账号" };
                        let account_label_width = ui.painter().layout_no_wrap(
                            account_label.to_owned(), egui::FontId::proportional(13.), ui.tokens().foreground,
                        ).size().x.ceil();
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.;
                            native_field_label(ui, account_label, account_label_width, 24.);
                            let account_name = projection::account_display_name(account);
                            let groups_label = if en { "Groups" } else { "分组" };
                            let retry_label = if en { "Retry sign-in" } else { "重试登录" };
                            let sign_in_label = if en { "Sign in" } else { "去登录" };
                            let show_sign_in = !signed && !checking && !signing;
                            let retry_account = raw.as_ref().filter(|raw| {
                                show_sign_in && text(&raw["login_failure"]) == "session_limit"
                                    && !text(&raw["login_failure_at"]).is_empty()
                            });
                            let groups_width = native_tight_button_width(ui, groups_label);
                            let mut actions_width = groups_width + 24. + 4.;
                            if retry_account.is_some() {
                                actions_width += native_tight_button_width(ui, retry_label) + 4.;
                            }
                            if show_sign_in {
                                actions_width += native_tight_button_width(ui, sign_in_label) + 4.;
                            }
                            let name_width = (row_width - account_label_width - actions_width - 8.).max(0.);
                            ui.allocate_ui_with_layout(
                                Vec2::new(name_width, 24.),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_min_width(name_width);
                                    if native_plain_link(
                                        ui,
                                        ("relay-account-name", account.id.as_str()),
                                        &account_name,
                                        &account_name,
                                        true,
                                        13.,
                                    ).clicked() {
                                        self.open_dashboard(api, account, raw.as_ref(), current_station);
                                    }
                                },
                            );
                            ui.allocate_ui_with_layout(
                                Vec2::new(actions_width, 24.),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.;
                                if native_compact_button(
                                    ui,
                                    groups_label,
                                    groups_width,
                                    signed && !checking && !signing,
                                    13.,
                                )
                                .clicked()
                                {
                                    self.open_group_manager(api, account, en);
                                }
                                if native_icon_button(
                                    ui,
                                    "↻",
                                    signed && !checking && !signing,
                                )
                                .clicked()
                                {
                                    if let Some(raw) = raw.as_ref() {
                                        self.relay_resources_requested
                                            .insert(account.id.clone(), format!("manual:{}", api.snapshot["revision"]));
                                        let _ = raw;
                                    }
                                    self.pending.push(api.dispatch(
                                        "relay_accounts",
                                        "resources.refresh",
                                        json!({
                                            "account_id": account.id,
                                            "force": true,
                                        }),
                                    ));
                                }
                                if let Some(raw) = retry_account
                                    && native_compact_button(
                                        ui,
                                        retry_label,
                                        native_tight_button_width(ui, retry_label),
                                        true,
                                        13.,
                                    )
                                    .clicked()
                                {
                                    self.retry_relay_restore(api, raw);
                                }
                                if show_sign_in
                                    && native_compact_button(
                                        ui,
                                        sign_in_label,
                                        native_tight_button_width(ui, sign_in_label),
                                        true,
                                        13.,
                                    )
                                    .clicked()
                                {
                                    self.start_account_login(api, account, current_station);
                                }
                            });
                        });
                        if let Some(raw) = raw.as_ref() {
                            let failure = text(&raw["login_failure"]);
                            if !signed && !failure.is_empty() {
                                let message = login_failure_message(failure, en);
                                if !message.is_empty() {
                                    ui.add(egui::Label::new(RichText::new(message).size(12.).color(ui.tokens().muted_foreground)).wrap());
                                }
                            } else if !signed && raw["password_saved"] != true {
                                ui.add(egui::Label::new(
                                    RichText::new(if en { "Save a password to use automatic sign-in." } else { "未保存密码，无法自动登录。" })
                                        .size(12.)
                                        .color(ui.tokens().muted_foreground),
                                ).wrap());
                            }
                            if signed && raw["resource_status"] != "ready" {
                                let message = if raw["resource_status"] == "idle" {
                                    if en { "API resources have not been loaded. Select Refresh Resources." } else { "尚未加载 API 资源。请点击“刷新”。" }
                                } else if en { "API resources could not be loaded. Select Refresh; if the problem continues, sign in again." } else { "无法加载 API 资源。请点击“刷新”；若问题持续，请重新登录。" };
                                ui.add(egui::Label::new(RichText::new(message).size(12.).color(ui.tokens().muted_foreground)).wrap());
                            }
                            if account.auto_grouping
                                && raw["request_retry_after_seconds"].as_u64().unwrap_or(0) > 0
                            {
                                ui.add(egui::Label::new(
                                    RichText::new(if en {
                                        "The station rate limited the last request. Requests are paused and will resume later."
                                    } else {
                                        "上次请求受到上游限流，已暂停请求，稍后自动继续。"
                                    })
                                    .size(12.)
                                    .color(ui.tokens().muted_foreground),
                                ).wrap());
                            } else if account.auto_grouping
                                && raw["pending_operation_count"].as_u64().unwrap_or(0) > 0
                            {
                                let count = raw["pending_operation_count"].as_u64().unwrap_or(0);
                                ui.add(egui::Label::new(
                                    RichText::new(if en {
                                        format!("Arranging keys in the background, {count} changes remaining. Ready keys remain available.")
                                    } else {
                                        format!("后台正在逐个整理密钥，还剩 {count} 项。可继续使用已就绪的密钥。")
                                    })
                                    .size(12.)
                                    .color(ui.tokens().muted_foreground),
                                ).wrap());
                            }
                        }
                    }
                    self.relay.show_login_status(ui, api, en);
                }
                ui.add_space(12.);
                    });
            });
        });
    }

    fn official_accounts_section(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        provider: &Value,
        en: bool,
    ) {
        let provider_id = text(&provider["id"]).to_owned();
        let accounts = provider["accounts"]
            .as_array()
            .filter(|rows| !rows.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                provider["auth_accounts"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            });
        ui.add_space(8.);
        ui.separator();
        let mut cells: Vec<AuthAccountCell> = Vec::new();
        for account in &accounts {
            let reference = text(&account["ref"]).trim().to_owned();
            if reference.is_empty() {
                continue;
            }
            let key = auth_status_key(&provider_id, &reference);
            let cached = self.auth_statuses.get(&key).cloned();
            let status = match cached.as_ref() {
                Some(value) => effective_auth_status(account, value),
                None => effective_auth_status(account, &Value::Null),
            };
            let wants_poll = cached.is_none() || status == "authorizing";
            let request_pending = self.auth_requests.iter().any(|(_, pending, method)| {
                pending == &key && method == "service_provider.auth_status"
            });
            let due = self
                .auth_poll_at
                .get(&key)
                .is_none_or(|time| time.elapsed() >= std::time::Duration::from_secs(1));
            if wants_poll && !request_pending && due {
                let id = api.operation(
                    "providers_models",
                    "service_provider.auth_status",
                    json!({"provider_id": provider_id, "account_ref": reference}),
                );
                self.auth_requests.push((
                    id,
                    key.clone(),
                    "service_provider.auth_status".to_owned(),
                ));
                self.auth_poll_at
                    .insert(key.clone(), web_time::Instant::now());
            }
            let status = match self.auth_statuses.get(&key) {
                Some(value) => effective_auth_status(account, value),
                None => status,
            };
            cells.push(AuthAccountCell {
                reference,
                name: auth_account_display(account, en),
                status: auth_status_label(status, en).to_owned(),
                alert: status == "expired",
            });
        }
        if !cells
            .iter()
            .any(|cell| cell.reference == self.selected_auth_account)
        {
            self.selected_auth_account = cells
                .first()
                .map(|cell| cell.reference.clone())
                .unwrap_or_default();
        }
        let selected_ref = self.selected_auth_account.clone();
        let sibling_key = auth_status_key(&provider_id, "");
        let selected_key = auth_status_key(&provider_id, &selected_ref);
        let action_busy = self.auth_requests.iter().any(|(_, key, method)| {
            key.contains('\u{1f}')
                && key.starts_with(&provider_id)
                && method != "service_provider.auth_status"
        });
        let sibling_pending = self
            .auth_requests
            .iter()
            .any(|(_, key, method)| method == "service_provider.auth_start" && key == &sibling_key);
        let selected_relogin_pending = self.auth_requests.iter().any(|(_, key, method)| {
            method == "service_provider.auth_start" && key == &selected_key
        });
        let selected_logout_pending = self.auth_requests.iter().any(|(_, key, method)| {
            method == "service_provider.auth_logout" && key == &selected_key
        });
        let mut add_clicked = false;
        let mut remove_clicked = false;
        let title = if en { "Account links" } else { "账号关联" };
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 24.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add(egui::Label::new(RichText::new(title).semibold()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.;
                    if !selected_ref.is_empty() {
                        let enabled = busy_action_enabled(
                            selected_logout_pending,
                            api.committing || api.busy || (action_busy && !selected_logout_pending),
                        );
                        let response = native_icon_button_busy_sized(
                            ui,
                            "−",
                            enabled,
                            selected_logout_pending,
                            22.,
                        );
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                enabled,
                                if en { "Sign out" } else { "退出登录" },
                            )
                        });
                        if response.clicked() && enabled && !selected_logout_pending {
                            remove_clicked = true;
                        }
                    }
                    if accounts.len() < 8 {
                        let enabled = busy_action_enabled(
                            sibling_pending,
                            api.committing || api.busy || (action_busy && !sibling_pending),
                        );
                        let response =
                            native_icon_button_busy_sized(ui, "+", enabled, sibling_pending, 22.);
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                enabled,
                                if en { "Add account" } else { "添加账号" },
                            )
                        });
                        if response.clicked() && enabled && !sibling_pending {
                            add_clicked = true;
                        }
                    }
                });
            },
        );
        if add_clicked {
            let id = api.operation(
                "providers_models",
                "service_provider.auth_start",
                json!({"provider_id": provider_id}),
            );
            self.auth_requests.push((
                id,
                auth_status_key(&provider_id, ""),
                "service_provider.auth_start".to_owned(),
            ));
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(1));
        }
        if remove_clicked {
            if let Some(cell) = cells
                .iter()
                .find(|cell| cell.reference == self.selected_auth_account)
            {
                self.auth_logout_account = Some(cell.reference.clone());
                let (title, message) = official_logout_copy(&cell.name, en);
                self.confirm = Some(Confirm::with_details(
                    title,
                    message,
                    if en { "Sign out" } else { "退出登录" }.to_owned(),
                    if en { "Cancel" } else { "取消" }.to_owned(),
                    true,
                    "service_provider.auth_logout",
                    json!({"provider_id": provider_id, "account_ref": cell.reference}),
                ));
            }
        }
        if cells.is_empty() {
            let (rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 40.), egui::Sense::hover());
            ui.painter().rect(
                rect,
                0.,
                ui.tokens().background,
                egui::Stroke::new(1_f32, ui.tokens().border),
                egui::StrokeKind::Inside,
            );
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                if en {
                    "No accounts connected yet"
                } else {
                    "还没有连接账号"
                },
                egui::FontId::proportional(12.),
                ui.tokens().muted_foreground,
            );
        } else {
            let (account_width, status_width) = official_account_column_widths(&cells, |label| {
                ui.painter()
                    .layout_no_wrap(
                        label.to_owned(),
                        egui::FontId::proportional(13.),
                        ui.tokens().foreground,
                    )
                    .size()
                    .x
            });
            let table_width = (ui.available_width() - 2.).max(238.);
            table_frame(ui, |ui| {
                ui.set_min_width(table_width);
                ui.set_max_width(table_width);
                ui.set_min_height(90.);
                let (header, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 24.),
                    egui::Sense::hover(),
                );
                ui.painter().text(
                    header.left_center() + Vec2::new(8., 0.),
                    egui::Align2::LEFT_CENTER,
                    if en { "Accounts" } else { "账号" },
                    crate::table_header_font(),
                    ui.tokens().foreground,
                );
                ui.painter().text(
                    egui::pos2(header.left() + account_width + 8., header.center().y),
                    egui::Align2::LEFT_CENTER,
                    if en { "Status" } else { "状态" },
                    crate::table_header_font(),
                    ui.tokens().foreground,
                );
                ui.painter().vline(
                    header.left() + account_width,
                    header.y_range(),
                    egui::Stroke::new(1_f32, ui.tokens().border),
                );
                ui.painter().hline(
                    header.x_range(),
                    header.bottom(),
                    egui::Stroke::new(1_f32, ui.tokens().border),
                );
                for cell in &cells {
                    let selected = cell.reference == self.selected_auth_account;
                    let (row_rect, response) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 22.),
                        egui::Sense::click(),
                    );
                    describe_table_row(
                        &response,
                        selected,
                        format!("{}, {}", cell.name, cell.status),
                    );
                    if selected {
                        ui.painter()
                            .rect_filled(row_rect, 0., table_selected_fill(ui));
                    } else if ui.rect_contains_pointer(row_rect) {
                        ui.painter().rect_filled(row_rect, 0., ui.tokens().muted);
                    }
                    let ink = if cell.alert {
                        crate::theme::WARNING
                    } else {
                        table_selected_ink(ui, selected)
                    };
                    paint_truncated_cell(
                        ui,
                        egui::Rect::from_min_max(
                            egui::pos2(row_rect.left(), row_rect.top()),
                            egui::pos2(row_rect.left() + account_width, row_rect.bottom()),
                        ),
                        &cell.name,
                        ink,
                    );
                    paint_truncated_cell(
                        ui,
                        egui::Rect::from_min_max(
                            egui::pos2(row_rect.left() + account_width, row_rect.top()),
                            egui::pos2(
                                row_rect.left() + account_width + status_width,
                                row_rect.bottom(),
                            ),
                        ),
                        &cell.status,
                        ink,
                    );
                    if response.clicked() {
                        self.selected_auth_account.clone_from(&cell.reference);
                    }
                }
                let used_height = 24. + cells.len() as f32 * 22.;
                if cells.len() < 3 {
                    ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), (90. - used_height).max(0.)),
                        egui::Sense::hover(),
                    );
                }
            });
            if let Some(cell) = cells
                .iter()
                .find(|cell| cell.reference == self.selected_auth_account)
                .cloned()
            {
                ui.add_space(4.);
                ui.horizontal_wrapped(|ui| {
                    native_field_label(ui, if en { "Account" } else { "账号" }, 88., 24.);
                    ui.add(egui::Label::new(RichText::new(cell.name.clone())).wrap());
                });
                if cell.alert {
                    ui.horizontal(|ui| {
                        native_field_label(ui, "", 88., 24.);
                        let label = if en { "Sign in again" } else { "重新登录" };
                        let enabled = busy_action_enabled(
                            selected_relogin_pending,
                            api.committing
                                || api.busy
                                || (action_busy && !selected_relogin_pending),
                        );
                        if native_compact_button_busy(
                            ui,
                            label,
                            native_compact_button_width(label),
                            enabled,
                            selected_relogin_pending,
                            13.,
                        )
                        .clicked()
                            && enabled
                            && !selected_relogin_pending
                        {
                            let id = api.operation(
                                "providers_models",
                                "service_provider.auth_start",
                                json!({
                                    "provider_id": provider_id,
                                    "account_ref": cell.reference,
                                }),
                            );
                            self.auth_requests.push((
                                id,
                                auth_status_key(&provider_id, &cell.reference),
                                "service_provider.auth_start".to_owned(),
                            ));
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_secs(1));
                        }
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(if en {
                                "This sign-in could not be renewed automatically. Sign in to this account again."
                            } else {
                                "这次登录无法自动续期，请重新登录该账号。"
                            })
                            .size(12.)
                            .color(ui.tokens().muted_foreground),
                        )
                        .wrap(),
                    );
                }
            }
        }
        if cells
            .iter()
            .any(|cell| cell.status == auth_status_label("authorizing", en))
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    fn start_station_login(&mut self, api: &mut Api, station: &projection::RelayStation) {
        let kind = station.kind.trim();
        if kind.is_empty() {
            api.error(if api.english() {
                "Could not detect the relay type. Check the station URL."
            } else {
                "无法识别中转站类别。请检查站点地址。"
            });
            return;
        }
        let stamp = web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let label = if station.name.trim().is_empty() {
            station.origin.clone()
        } else {
            station.name.clone()
        };
        self.relay.start_browser_login(
            api,
            json!({
                "account_id": format!("login-{stamp:x}"),
                "type": kind,
                "label": &label,
                "origin": &station.origin,
                "pending_account": true,
                "station_id": &station.id,
                "station_name": &label,
                "station_type": kind,
                "station_origin": &station.origin,
            }),
        );
    }

    fn start_account_login(
        &mut self,
        api: &mut Api,
        account: &projection::RelayAccount,
        station: &projection::RelayStation,
    ) {
        let raw = raw_relay_account(&api.snapshot, &account.id).cloned();
        let kind = raw
            .as_ref()
            .map(|row| text(&row["type"]).to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| account.kind.clone());
        if kind.is_empty() {
            api.error(if api.english() {
                "Could not detect the relay type. Check the station URL."
            } else {
                "无法识别中转站类别。请检查站点地址。"
            });
            return;
        }
        let label = raw
            .as_ref()
            .map(|row| text(&row["label"]).trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                if station.name.trim().is_empty() {
                    station.origin.clone()
                } else {
                    station.name.clone()
                }
            });
        let mut payload = json!({
            "account_id": &account.id,
            "type": kind,
            "label": label,
            "origin": &account.origin,
            "pending_account": false,
        });
        if !account.username.trim().is_empty() {
            payload["username"] = json!(account.username.trim());
        }
        self.relay.start_browser_login(api, payload);
    }

    fn open_dashboard(
        &mut self,
        api: &mut Api,
        account: &projection::RelayAccount,
        raw: Option<&Value>,
        station: &projection::RelayStation,
    ) {
        let dashboard = raw
            .and_then(|raw| raw["dashboard_path"].as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let kind = raw
                    .map(|raw| text(&raw["type"]))
                    .filter(|value| !value.is_empty())
                    .unwrap_or(station.kind.as_str());
                match kind {
                    "newapi" => Some("console".to_owned()),
                    "sub2api" => Some("dashboard".to_owned()),
                    _ => None,
                }
            });
        let origin = if account.origin.trim().is_empty() {
            station.origin.clone()
        } else {
            account.origin.clone()
        };
        if origin.trim().is_empty() {
            api.error(if api.english() {
                "The station address is unavailable."
            } else {
                "中转站地址不可用。"
            });
            return;
        }
        let kind = raw
            .map(|raw| text(&raw["type"]))
            .filter(|value| !value.is_empty())
            .unwrap_or(station.kind.as_str());
        let label = raw
            .map(|raw| text(&raw["label"]).trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if station.name.trim().is_empty() {
                    origin.clone()
                } else {
                    station.name.clone()
                }
            });
        self.relay.open_dashboard(
            api,
            json!({
                "account_id": &account.id,
                "type": kind,
                "label": label,
                "origin": origin,
                "dashboard_path": dashboard,
            }),
        );
    }

    fn retry_relay_restore(&mut self, api: &mut Api, raw: &Value) {
        let payload = relay_restore_retry_payload(raw);
        let request = api.host("/host/relay/restore", payload);
        self.relay_restore = Some((request, text(&raw["id"]).to_owned()));
    }

    fn confirm_remove_account(
        &mut self,
        api: &mut Api,
        accounts: &[projection::RelayAccount],
        english: bool,
    ) {
        let Some(account) = accounts
            .iter()
            .find(|account| account.id == self.selected_account)
        else {
            return;
        };
        self.delete_confirm_account = Some(account.id.clone());
        let label = projection::account_display_name(account);
        let keys = account.resources.len();
        let models = raw_relay_account(&api.snapshot, &account.id)
            .and_then(|raw| raw["linked_model_count"].as_u64())
            .unwrap_or(0);
        let mut message = if english {
            format!(
                "This removes {label}, its local session, and {keys} locally managed API key(s). It does not delete remote API keys."
            )
        } else {
            format!(
                "将从本机移除“{label}”、其会话和 {keys} 个本机管理的 API 密钥，不会删除远端 API 密钥。"
            )
        };
        if models > 0 {
            message.push('\n');
            message.push_str(&if english {
                format!("The {models} model(s) using these keys are kept as independent models.")
            } else {
                format!("使用这些密钥的 {models} 个模型会保留为独立模型。")
            });
        }
        self.confirm = Some(Confirm::relay_details(
            if english {
                "Remove relay connection locally?"
            } else {
                "从本机移除中转站连接？"
            }
            .into(),
            message,
            if english {
                "Remove locally"
            } else {
                "从本机移除"
            }
            .into(),
            true,
            "account.delete",
            json!({"id": account.id, "dependency_policy": "detach"}),
        ));
    }

    fn open_group_manager(
        &mut self,
        api: &mut Api,
        account: &projection::RelayAccount,
        english: bool,
    ) {
        if let Some(raw) = raw_relay_account(&api.snapshot, &account.id).cloned() {
            let mut sheet = GroupSheet::new(
                &raw,
                api.snapshot["revision"].as_u64().unwrap_or_default(),
                english,
            );
            sheet.set_loading(true);
            self.group = Some(sheet);
        }
        let id = api.operation(
            "relay_accounts",
            "resources.refresh",
            json!({"account_id": &account.id, "force": true}),
        );
        self.group_refresh = Some((id, account.id.clone()));
    }

    fn matches(&self, values: &[&str]) -> bool {
        let needle = self.search.trim().to_lowercase();
        needle.is_empty()
            || values
                .iter()
                .any(|value| value.to_lowercase().contains(&needle))
    }

    fn provider_toolbar(&mut self, ui: &mut egui::Ui, api: &Api, page: &str, show_wizard: bool) {
        let english = api.english();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 12.;
            let mut active = usize::from(page == "routes");
            let labels = if english {
                ["Providers", "Routes"]
            } else {
                ["供应商", "路由"]
            };
            if ui
                .add(shadcn_egui::components::tabs::Tabs::new(
                    &mut active,
                    &labels,
                ))
                .changed()
            {
                ui.ctx().data_mut(|data| {
                    data.insert_temp(
                        egui::Id::new("young-router-provider-tab"),
                        ["providers", "routes"][active].to_owned(),
                    )
                });
                ui.ctx().request_repaint();
            }
            if !show_wizard {
                return;
            }
            let wizard_label = if english {
                "Add wizard…"
            } else {
                "添加向导…"
            };
            if native_action_button(
                ui,
                wizard_label,
                Vec2::new(native_tight_button_width(ui, wizard_label), 30.),
                true,
                false,
                NativeButtonKind::Secondary,
            )
            .clicked()
            {
                self.add_provider();
            }
        });
    }

    fn provider_list(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let english = api.english();
        self.provider_toolbar(ui, api, "providers", false);
        ui.add_space(6.);
        let (title, hint) = empty_provider_copy(english);
        ui.vertical_centered(|ui| {
            ui.add_space(24.);
            let (glyph, _) = ui.allocate_exact_size(Vec2::splat(44.), egui::Sense::hover());
            ui.painter()
                .circle_filled(glyph.center(), 22., ui.tokens().menu_active());
            shadcn_egui::components::icon::paint_icon(
                ui.painter(),
                glyph.shrink(11.),
                &shadcn_egui::icons::lucide::DATABASE,
                ui.tokens().foreground,
                1.6,
            );
            ui.add_space(8.);
            ui.label(RichText::new(title).size(17.).semibold());
            ui.add_space(8.);
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width().min(380.), 0.),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(hint).color(ui.tokens().muted_foreground))
                            .wrap(),
                    );
                },
            );
            ui.add_space(14.);
            let label = empty_provider_wizard_label(english);
            if native_action_button(
                ui,
                label,
                Vec2::new(native_tight_button_width(ui, label) + 8., 32.),
                true,
                false,
                NativeButtonKind::Primary,
            )
            .clicked()
            {
                self.add_provider();
            }
        });
    }

    fn routes(&mut self, ui: &mut egui::Ui, api: &mut Api, providers: &[Value]) {
        self.routes_workspace(ui, api, providers);
    }

    fn public_models(&mut self, ui: &mut egui::Ui, api: &mut Api, providers: &[Value]) {
        let english = api.english();
        let mut names = BTreeMap::<String, usize>::new();
        for provider in providers {
            for model in provider["models"].as_array().into_iter().flatten() {
                let name = text(&model["model_name"]);
                if !name.is_empty() {
                    *names.entry(name.to_owned()).or_default() += 1;
                }
            }
        }
        let mut visible = 0;
        for (name, count) in names {
            if !self.matches(&[&name]) {
                continue;
            }
            visible += 1;
            let active = api.snapshot["domains"]["providers_models"]["model_contexts"]
                .get(name.as_str())
                .filter(|row| row.is_object())
                .cloned();
            ui.push_id(&name, |ui| {
                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&name).semibold());
                        ui.small(format!("{count} 条线路"));
                        if let Some(model) = &active {
                            if let Some(window) = model["max_input_tokens"].as_u64() {
                                ui.small(format!("上下文 {window}"));
                            }
                        } else {
                            ui.small("尚未生效");
                        }
                        if native_action_button(
                            ui,
                            "编辑",
                            Vec2::new(native_tight_button_width(ui, "编辑").max(72.), 20.),
                            true,
                            false,
                            NativeButtonKind::Secondary,
                        )
                        .clicked()
                        {
                            self.editor = Some(Editor::public(&name));
                        }
                        if native_action_button(
                            ui,
                            "删除",
                            Vec2::new(native_tight_button_width(ui, "删除").max(72.), 20.),
                            true,
                            false,
                            NativeButtonKind::Destructive,
                        )
                        .clicked()
                        {
                            self.confirm = Some(Confirm::new(
                                format!("删除公开模型“{name}”的全部线路及回退引用？应用后生效。"),
                                "public.model_delete",
                                json!({"public_model":name}),
                            ));
                        }
                    });
                });
                ui.add_space(6.);
            });
        }
        if visible == 0 {
            ui.label(if english {
                "No matching public models."
            } else {
                "暂无匹配的公开模型。"
            });
        }
    }
}

pub(crate) fn window_focused(ui: &egui::Ui) -> bool {
    ui.ctx()
        .input(|input| input.viewport().focused.unwrap_or(true))
}

fn empty_provider_copy(english: bool) -> (&'static str, &'static str) {
    if english {
        (
            "Add your first provider",
            "Connect an upstream provider to start routing models through Young Router.",
        )
    } else {
        (
            "添加第一个供应商",
            "连接一个上游供应商后，即可在漾路由中管理和路由模型。",
        )
    }
}

fn empty_provider_wizard_label(english: bool) -> &'static str {
    if english {
        "Add wizard…"
    } else {
        "添加向导…"
    }
}

#[cfg(test)]
mod empty_provider_tests {
    use super::{
        empty_provider_copy, empty_provider_wizard_label, light_tokens, native_checkbox_fill,
    };

    #[test]
    fn empty_provider_state_uses_the_original_centered_wizard_entry() {
        assert_eq!(empty_provider_copy(false).0, "添加第一个供应商");
        assert_eq!(
            empty_provider_copy(false).1,
            "连接一个上游供应商后，即可在漾路由中管理和路由模型。"
        );
        assert_eq!(empty_provider_copy(true).0, "Add your first provider");
        assert_eq!(
            empty_provider_copy(true).1,
            "Connect an upstream provider to start routing models through Young Router."
        );
        assert_eq!(empty_provider_wizard_label(false), "添加向导…");
        assert_eq!(empty_provider_wizard_label(true), "Add wizard…");
    }

    #[test]
    fn provider_checkbox_uses_the_shadcn_control_tokens() {
        let tokens = light_tokens();
        assert_eq!(
            native_checkbox_fill(tokens, true, false, true),
            tokens.primary
        );
        assert_eq!(
            native_checkbox_fill(tokens, true, true, true),
            tokens.primary_hover()
        );
        assert_eq!(
            native_checkbox_fill(tokens, true, false, false),
            tokens.selected_unfocused()
        );
        assert_eq!(
            native_checkbox_fill(tokens, false, false, true),
            tokens.muted
        );
    }
}

const MODEL_DELETE_CONFIRM_SAMPLE: usize = 8;

fn delete_models_confirm(
    provider_id: &str,
    targets: &[String],
    models: &[Value],
    english: bool,
) -> Confirm {
    let labels = targets
        .iter()
        .filter_map(|id| models.iter().find(|model| text(&model["id"]) == id))
        .map(|model| {
            let label = text(&model["display_name"]).trim();
            if label.is_empty() {
                let label = text(&model["model_name"]).trim();
                if label.is_empty() {
                    text(&model["id"]).to_owned()
                } else {
                    label.to_owned()
                }
            } else {
                label.to_owned()
            }
        })
        .collect::<Vec<_>>();
    let title = if targets.len() == 1 {
        if english {
            "Delete model?".to_owned()
        } else {
            "删除模型?".to_owned()
        }
    } else if english {
        format!("Delete {} models?", targets.len())
    } else {
        format!("删除 {} 个模型?", targets.len())
    };
    let listed = if labels.len() > MODEL_DELETE_CONFIRM_SAMPLE {
        format!("{}\n…", labels[..MODEL_DELETE_CONFIRM_SAMPLE].join("\n"))
    } else {
        labels.join("\n")
    };
    let message = if targets.len() == 1 {
        listed
    } else if english {
        format!("Delete these {} models:\n{listed}", targets.len())
    } else {
        format!("将删除以下 {} 个模型：\n{listed}", targets.len())
    };
    let (action, payload) = if targets.len() == 1 {
        (
            "model.delete",
            json!({"provider_id":provider_id,"model_id":targets[0]}),
        )
    } else {
        (
            "model.delete_many",
            json!({"provider_id":provider_id,"model_ids":targets}),
        )
    };
    Confirm::with_details(
        title,
        message,
        if english { "Delete" } else { "删除" }.into(),
        if english { "Cancel" } else { "取消" }.into(),
        true,
        action,
        payload,
    )
}

fn valid_speed(speed: &Value) -> Option<(f64, f64)> {
    if speed["status"] != "ok" {
        return None;
    }
    let rate = speed["output_token_count_per_second"].as_f64()?;
    let first = speed["first_token_seconds"].as_f64()?;
    if !rate.is_finite() || rate <= 0. || !first.is_finite() || first < 0. {
        return None;
    }
    Some((rate, first))
}

#[cfg(test)]
mod speed_group_tests {
    use super::{delete_models_confirm, provider_delete_message, valid_speed};
    use serde_json::json;

    #[test]
    fn live_speed_accepts_a_rate_and_rejects_bursts_or_invalid_readings() {
        assert_eq!(
            valid_speed(
                &json!({"status":"ok","first_token_seconds":0.05,"output_token_count_per_second":10.})
            ),
            Some((10., 0.05))
        );
        for speed in [
            json!({"status":"error","first_token_seconds":0.1,"output_token_count_per_second":40.}),
            json!({"status":"ok","first_token_seconds":0.1,"output_token_count_per_second":0.}),
            json!({"status":"ok","first_token_seconds":-1.,"output_token_count_per_second":40.}),
            json!({"status":"ok","first_token_seconds":0.1}),
        ] {
            assert_eq!(valid_speed(&speed), None);
        }
    }

    #[test]
    fn provider_model_delete_uses_single_or_selected_set_payload() {
        let models = vec![
            json!({"id":"one","display_name":"Model One"}),
            json!({"id":"two","model_name":"model-two"}),
        ];
        let single = delete_models_confirm("provider-a", &["one".into()], &models, true);
        let (action, payload) = single.action_payload();
        assert_eq!(action, "model.delete");
        assert_eq!(
            payload,
            &json!({"provider_id":"provider-a","model_id":"one"})
        );

        let multiple =
            delete_models_confirm("provider-a", &["one".into(), "two".into()], &models, true);
        let (action, payload) = multiple.action_payload();
        assert_eq!(action, "model.delete_many");
        assert_eq!(
            payload,
            &json!({"provider_id":"provider-a","model_ids":["one","two"]})
        );
        let (_, copy) = multiple.copy();
        assert_eq!(copy, "Delete these 2 models:\nModel One\nmodel-two");
    }

    #[test]
    fn multi_model_delete_lists_at_most_eight_before_ellipsis() {
        let models: Vec<_> = (0..10)
            .map(|index| json!({"id":format!("m{index}"),"display_name":format!("Model {index}")}))
            .collect();
        let targets: Vec<_> = (0..10).map(|index| format!("m{index}")).collect();
        let confirm = delete_models_confirm("provider-a", &targets, &models, false);
        let (_, copy) = confirm.copy();
        assert!(copy.starts_with("将删除以下 10 个模型：\nModel 0\n"));
        assert!(copy.ends_with("Model 7\n…"));
        assert!(!copy.contains("Model 8"));
    }

    #[test]
    fn provider_delete_copy_uses_model_and_station_impact_wording() {
        assert_eq!(
            provider_delete_message("Relay", 3, None, true),
            "Relay (3 Models)"
        );
        assert_eq!(
            provider_delete_message("中转", 2, None, false),
            "中转 (2 模型)"
        );
        assert_eq!(
            provider_delete_message("Relay", 4, Some((2, 7)), true),
            "Removes Relay with 2 accounts and 7 locally managed keys, and deletes 4 models. Remote keys are kept."
        );
        assert_eq!(
            provider_delete_message("中转", 4, Some((2, 7)), false),
            "将从本机移除“中转”、其 2 个账号和 7 个本机管理的密钥，并删除 4 个模型。远端密钥保留。"
        );
    }

    #[test]
    fn relay_account_columns_fit_long_status_and_balance_before_the_name() {
        let rows = vec![
            super::RelayAccountCell {
                id: "a".into(),
                name: "very-long-account-address@example.com".into(),
                status: "Signed out".into(),
                balance: "$1234.56".into(),
                alert: false,
            },
            super::RelayAccountCell {
                id: "b".into(),
                name: "short".into(),
                status: "未确认".into(),
                balance: "无".into(),
                alert: true,
            },
            super::RelayAccountCell {
                id: "c".into(),
                name: "long-name-four".into(),
                status: "Signed in".into(),
                balance: "$1234.56".into(),
                alert: false,
            },
            super::RelayAccountCell {
                id: "d".into(),
                name: "long-name-five".into(),
                status: "未确认".into(),
                balance: "$12.00".into(),
                alert: false,
            },
            super::RelayAccountCell {
                id: "e".into(),
                name: "long-name-six".into(),
                status: "未确认".into(),
                balance: "$12.00".into(),
                alert: false,
            },
            super::RelayAccountCell {
                id: "f".into(),
                name: "long-name-seven".into(),
                status: "未确认".into(),
                balance: "$12.00".into(),
                alert: false,
            },
            super::RelayAccountCell {
                id: "g".into(),
                name: "long-name-eight".into(),
                status: "未确认".into(),
                balance: "$12.00".into(),
                alert: false,
            },
            super::RelayAccountCell {
                id: "h".into(),
                name: "long-name-nine".into(),
                status: "未确认".into(),
                balance: "$12.00".into(),
                alert: false,
            },
        ];
        let widths = super::relay_account_column_widths(&rows, |text| {
            let width: f32 = text
                .chars()
                .map(|c| if c.is_ascii() { 9. } else { 13. })
                .sum();
            width
        });
        assert_eq!(widths.1, 92.);
        assert_eq!(widths.2, 84.);
        assert_eq!(widths.0, 304. - 92. - 84.);
        assert!(widths.0 + widths.1 + widths.2 <= 304.);
    }

    #[test]
    fn relay_status_collapses_expired_and_unknown_to_the_original_states() {
        assert_eq!(
            super::relay_status_label(
                &super::projection::RelayAccount {
                    login_status: "expired".into(),
                    ..Default::default()
                },
                None,
                false,
                false,
                false
            ),
            "未登录"
        );
        assert_eq!(
            super::relay_status_label(
                &super::projection::RelayAccount::default(),
                None,
                false,
                false,
                true
            ),
            "Unverified"
        );
    }
}

#[cfg(test)]
mod auth_account_tests {
    use super::Providers;
    use super::{
        AuthAccountCell, auth_account_display, auth_status_key, auth_status_key_account,
        auth_status_label, effective_auth_status, normalized_auth_status,
        official_account_column_widths, official_logout_copy,
    };
    use crate::Api;
    use eframe::egui::{self, Pos2, Rect, vec2};
    use serde_json::json;

    fn render_section(
        provider: &serde_json::Value,
        english: bool,
        setup: impl FnOnce(&mut Providers),
    ) -> Vec<String> {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let mut providers = Providers::default();
        setup(&mut providers);
        let mut texts = Vec::new();
        for _ in 0..2 {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(420., 600.))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        providers.official_accounts_section(ui, &mut api, provider, english);
                    });
                },
            );
            texts = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(shape) => Some(shape.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
        }
        texts
    }

    #[test]
    fn official_accounts_section_renders_the_account_table_and_status() {
        let provider = json!({
            "id":"openai-provider",
            "accounts":[{"ref":"account-1","label":"user@example.com","account":"","status":"signed_out"}],
            "auth_accounts":[{"ref":"account-1","label":"user@example.com"}]
        });
        let texts = render_section(&provider, true, |providers| {
            providers.auth_statuses.insert(
                auth_status_key("openai-provider", "account-1"),
                json!({"auth_status":"signed_in"}),
            );
        });
        for expected in [
            "Account links",
            "Accounts",
            "Status",
            "user@example.com",
            "Signed in",
            "Account",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:#?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Signed out"));
        assert!(!texts.iter().any(|text| text == "Start login"));
    }

    #[test]
    fn expired_official_account_offers_relogin_with_the_original_hint() {
        let provider = json!({
            "id":"openai-provider",
            "accounts":[{"ref":"account-1","label":"user@example.com","status":"expired"}]
        });
        let texts = render_section(&provider, false, |providers| {
            providers.auth_statuses.insert(
                auth_status_key("openai-provider", "account-1"),
                json!({"auth_status":"expired"}),
            );
        });
        for expected in [
            "账号关联",
            "账号",
            "状态",
            "登录已过期",
            "重新登录",
            "这次登录无法自动续期，请重新登录该账号。",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:#?}"
            );
        }
    }

    #[test]
    fn authorizing_official_account_waits_without_painting_the_code_inline() {
        let provider = json!({
            "id":"openai-provider",
            "accounts":[{"ref":"account-1","label":"user@example.com","status":"authorizing"}]
        });
        let key = auth_status_key("openai-provider", "account-1");
        let texts = render_section(&provider, true, |providers| {
            providers.auth_statuses.insert(
                key.clone(),
                json!({
                    "auth_status":"authorizing",
                    "user_code":"ABCD-1234",
                    "verification_uri":"https://auth.openai.com/device"
                }),
            );
            providers.auth_poll_at.insert(key, web_time::Instant::now());
        });
        for expected in ["Waiting for sign-in"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:#?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "ABCD-1234"));
        assert!(
            !texts
                .iter()
                .any(|text| text == "https://auth.openai.com/device")
        );
    }

    #[test]
    fn auth_status_labels_match_the_original_provider_auth_copy() {
        assert_eq!(auth_status_label("signed_out", false), "未登录");
        assert_eq!(auth_status_label("signed_out", true), "Signed out");
        assert_eq!(auth_status_label("authorizing", false), "正在等待登录");
        assert_eq!(
            auth_status_label("authorizing", true),
            "Waiting for sign-in"
        );
        assert_eq!(auth_status_label("signed_in", false), "已登录");
        assert_eq!(auth_status_label("expired", false), "登录已过期");
        assert_eq!(auth_status_label("error", true), "Sign-in failed");
        assert_eq!(
            auth_status_label("unsupported", true),
            "Sign-in is unavailable"
        );
        assert_eq!(normalized_auth_status("unexpected"), "signed_out");
    }

    #[test]
    fn effective_auth_status_prefers_the_live_status_read_over_the_snapshot() {
        let account = json!({"status":"signed_out"});
        assert_eq!(
            effective_auth_status(&account, &json!({"auth_status":"authorizing"})),
            "authorizing"
        );
        assert_eq!(effective_auth_status(&account, &json!({})), "signed_out");
        assert_eq!(
            effective_auth_status(&json!({"auth_status":"signed_in"}), &json!({})),
            "signed_in"
        );
    }

    #[test]
    fn official_account_columns_follow_the_original_width_budget() {
        let rows = vec![
            AuthAccountCell {
                reference: "a".into(),
                name: "very-long-email-address@example.com".into(),
                status: "Waiting for sign-in".into(),
                alert: false,
            },
            AuthAccountCell {
                reference: "b".into(),
                name: "short@example.com".into(),
                status: "Signed in".into(),
                alert: false,
            },
        ];
        let widths = official_account_column_widths(&rows, |text| text.chars().count() as f32 * 9.);
        assert_eq!(widths.1, 92.);
        assert_eq!(widths.0, 208.);
        assert!(widths.0 + widths.1 <= 304.);
    }

    #[test]
    fn official_account_name_falls_back_to_account_then_label_then_placeholder() {
        assert_eq!(
            auth_account_display(&json!({"account":"user@example.com"}), true),
            "user@example.com"
        );
        assert_eq!(
            auth_account_display(&json!({"label":"ChatGPT"}), false),
            "ChatGPT"
        );
        assert_eq!(auth_account_display(&json!({}), true), "Account");
        assert_eq!(auth_account_display(&json!({}), false), "账号");
    }

    #[test]
    fn official_logout_confirmation_uses_the_original_wording() {
        assert_eq!(
            official_logout_copy("user@example.com", true).0,
            "Sign this account out?"
        );
        assert_eq!(
            official_logout_copy("user@example.com", true).1,
            "user@example.com is removed from this provider. Requests that used it move to the remaining accounts."
        );
        assert_eq!(
            official_logout_copy("user@example.com", false).0,
            "退出该账号的登录？"
        );
    }

    #[test]
    fn auth_status_keys_round_trip_provider_and_account() {
        let key = auth_status_key("ChatGPT", "account-1");
        assert_eq!(auth_status_key_account(&key), "account-1");
        assert!(key.starts_with("ChatGPT\u{1f}"));
        assert_eq!(auth_status_key_account("no-separator"), "");
    }
}

fn service_base_url(kind: &str) -> Option<&'static str> {
    match kind {
        "openai_login" => Some("https://api.openai.com/v1"),
        "workbuddy_login" => Some("https://copilot.tencent.com"),
        "workbuddy_global_login" => Some("https://www.workbuddy.ai"),
        "our_free_model_login" => Some("https://our-free-model.local"),
        _ => None,
    }
}

fn operation_summary(value: Value) -> Value {
    value["action_summary"]
        .as_object()
        .map(|summary| Value::Object(summary.clone()))
        .unwrap_or(value)
}

fn unique_key_name<'a>(existing: impl IntoIterator<Item = &'a str>) -> String {
    let existing: Vec<_> = existing.into_iter().collect();
    (1..)
        .map(|index| format!("key-{index}"))
        .find(|candidate| !existing.contains(&candidate.as_str()))
        .expect("an unused key name exists")
}

fn unique_provider_name<'a>(existing: impl IntoIterator<Item = &'a str>, base: &str) -> String {
    let existing: Vec<_> = existing.into_iter().collect();
    if !existing.contains(&base) {
        return base.to_owned();
    }
    (2..)
        .map(|index| format!("{base} {index}"))
        .find(|candidate| !existing.contains(&candidate.as_str()))
        .expect("an unused provider name exists")
}

fn provider_reaches_station(
    provider: &Value,
    stations: &[projection::RelayStation],
    station: &projection::RelayStation,
) -> bool {
    projection::provider_station(provider, stations)
        .is_some_and(|candidate| candidate.id == station.id)
        || projection::key_slots(provider)
            .iter()
            .any(|slot| slot.station_id == station.id)
}

fn provider_delete_message(
    label: &str,
    model_count: usize,
    removed_station: Option<(usize, usize)>,
    english: bool,
) -> String {
    if let Some((accounts, keys)) = removed_station {
        if english {
            format!(
                "Removes {label} with {accounts} accounts and {keys} locally managed keys, and deletes {model_count} models. Remote keys are kept."
            )
        } else {
            format!(
                "将从本机移除“{label}”、其 {accounts} 个账号和 {keys} 个本机管理的密钥，并删除 {model_count} 个模型。远端密钥保留。"
            )
        }
    } else if english {
        format!("{label} ({model_count} Models)")
    } else {
        format!("{label} ({model_count} 模型)")
    }
}

fn unique_model_name<'a>(existing: impl IntoIterator<Item = &'a str>, base: &str) -> String {
    unique_provider_name(existing, base)
}

fn is_login_provider(provider: &Value) -> bool {
    let kind = text(&provider["auth_kind"]);
    matches!(
        kind,
        "openai_login"
            | "workbuddy_login"
            | "workbuddy_global_login"
            | "our_free_model_login"
            | "our_free_model"
            | "our_free_model_kilo"
    )
}

fn integration_methods(
    provider_id: &str,
    auth_kind: &str,
    channel: &str,
) -> Option<(&'static str, &'static str, &'static str, bool)> {
    match auth_kind {
        "workbuddy_login" | "workbuddy" => {
            Some(("workbuddy", "workbuddy_status", "workbuddy_models", true))
        }
        "workbuddy_global_login" | "workbuddy-global" => Some((
            "workbuddy-global",
            "workbuddy_status",
            "workbuddy_models",
            true,
        )),
        "our_free_model_login" | "our_free_model" | "our_free_model_kilo" => {
            let provider = if channel == "kilo"
                || auth_kind == "our_free_model_kilo"
                || provider_id.to_lowercase().contains("kilo")
            {
                "our-free-model-kilo"
            } else {
                "our-free-model"
            };
            Some((
                provider,
                "our_free_model_status",
                "our_free_model_models",
                false,
            ))
        }
        _ => None,
    }
}

fn model_rate(
    model: &Value,
    slots: &[projection::KeySlot],
    provided_rows: &[projection::ProvidedRow],
    integration: Option<&Value>,
) -> Option<f64> {
    if let Some(rate) = projection::model_multiplier(model, slots, provided_rows) {
        return Some(rate);
    }
    if text(&model["order_mode"]) == "relay_multiplier"
        && let Some(rate) = model["effective_order"]
            .as_f64()
            .or_else(|| model["order"].as_f64())
            .filter(|rate| rate.is_finite() && *rate >= 0.)
    {
        return Some(rate);
    }
    if let Some(rate) = rate_value(model) {
        return Some(rate);
    }
    let rows = integration?.get("models")?.as_array()?;
    let upstream = text(&model["upstream_model"]);
    let public = text(&model["model_name"]);
    for row in rows {
        let id = text(&row["id"]);
        let name = text(&row["name"]);
        let matches = id == upstream || id == public || name == upstream || name == public;
        if matches && let Some(rate) = rate_value(row) {
            return Some(rate);
        }
    }
    None
}

fn rate_value(row: &Value) -> Option<f64> {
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

fn rate_text(rate: f64) -> String {
    let mut text = format!("×{rate:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

const NATIVE_GRAY_BUTTON_WIDTH: f32 = 72.;
const INSPECTOR_GAP: f32 = 6.;

#[cfg(test)]
fn light_tokens() -> Tokens {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    Tokens::from_context(&ctx)
}

fn describe_table_row(response: &egui::Response, selected: bool, label: impl AsRef<str>) {
    response.widget_info(|| table_row_widget_info(response.enabled(), selected, label.as_ref()));
}

fn table_row_widget_info(enabled: bool, selected: bool, label: &str) -> egui::WidgetInfo {
    egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, enabled, selected, label)
}

fn model_selection_after_click(
    visible_ids: &[String],
    selected_ids: &std::collections::BTreeSet<String>,
    anchor: &str,
    clicked: &str,
    toggle: bool,
    extend: bool,
) -> std::collections::BTreeSet<String> {
    if extend {
        if let (Some(anchor_index), Some(clicked_index)) = (
            visible_ids.iter().position(|id| id == anchor),
            visible_ids.iter().position(|id| id == clicked),
        ) {
            let range: std::collections::BTreeSet<_> = visible_ids
                [anchor_index.min(clicked_index)..=anchor_index.max(clicked_index)]
                .iter()
                .cloned()
                .collect();
            return if toggle {
                selected_ids.union(&range).cloned().collect()
            } else {
                range
            };
        }
    }

    if toggle {
        let mut next = selected_ids.clone();
        if !next.insert(clicked.to_owned()) {
            next.remove(clicked);
        }
        next
    } else {
        [clicked.to_owned()].into_iter().collect()
    }
}

pub(crate) fn table_selected_fill(ui: &egui::Ui) -> Color32 {
    ui.tokens().menu_active()
}

pub(crate) fn table_selected_ink(ui: &egui::Ui, selected: bool) -> Color32 {
    ui.tokens().menu_ink(selected)
}

fn table_frame<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let tokens = ui.tokens();
    egui::Frame::NONE
        .fill(tokens.background)
        .stroke(egui::Stroke::new(1_f32, tokens.border))
        .corner_radius(6.)
        .inner_margin(0.)
        .show(ui, add)
        .inner
}

fn native_input(
    ui: &mut egui::Ui,
    value: &mut String,
    width: f32,
    id_salt: Option<&str>,
    enabled: bool,
) -> egui::Response {
    let tokens = ui.tokens();
    let inner_width = (width - 18.).max(20.);
    let result = egui::Frame::NONE
        .fill(tokens.background)
        .stroke(egui::Stroke::new(1_f32, tokens.input))
        .corner_radius(5.)
        .inner_margin(egui::Margin::symmetric(8, 0))
        .show(ui, |ui| {
            ui.set_min_width(inner_width);
            ui.set_max_width(inner_width);
            let mut edit = egui::TextEdit::singleline(value)
                .frame(egui::Frame::NONE)
                .margin(egui::Margin::same(0))
                .text_color(tokens.foreground)
                .font(egui::TextStyle::Body)
                .vertical_align(egui::Align::Center);
            if let Some(salt) = id_salt {
                edit = edit.id_salt(salt);
            }
            ui.add_enabled_ui(enabled, |ui| {
                ui.add_sized(Vec2::new(inner_width, 24.), edit)
            })
            .inner
        });
    let border = if result.inner.has_focus() {
        tokens.ring
    } else if result.inner.hovered() {
        tokens.ring
    } else {
        tokens.input
    };
    ui.painter().rect_stroke(
        result.response.rect,
        5.,
        egui::Stroke::new(
            if result.inner.has_focus() {
                2_f32
            } else {
                1_f32
            },
            border,
        ),
        egui::StrokeKind::Inside,
    );
    result.inner
}

fn native_field_label(ui: &mut egui::Ui, label: &str, width: f32, height: f32) {
    let ink = ui.tokens().foreground;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), egui::FontId::proportional(13.), ink);
    ui.painter().galley(
        egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5),
        galley,
        ink,
    );
}

pub(crate) fn native_navigation_link_width(ui: &egui::Ui, label: &str) -> f32 {
    let ink = ui.tokens().primary;
    ui.painter()
        .layout_no_wrap(
            label.to_owned(),
            crate::semibold_font(crate::UI_FONT_SIZE),
            ink,
        )
        .size()
        .x
}

pub(crate) fn native_navigation_link_ink(tokens: Tokens, enabled: bool, hovered: bool) -> Color32 {
    if !enabled {
        tokens.muted_foreground
    } else if hovered {
        tokens.primary_hover()
    } else {
        tokens.primary
    }
}

/// A navigation link whose title stays in the semibold link ink until the
/// pointer reaches it; hover then switches it to the control accent and adds
/// the single underline AppKit uses for `NSBezelStyleInline` links.
pub(crate) fn native_navigation_link(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id_salt: impl std::hash::Hash,
    label: &str,
    accessible_label: &str,
    enabled: bool,
) -> egui::Response {
    let response = ui.interact(
        rect,
        egui::Id::new(("native-navigation-link", id_salt)),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let hovered = enabled && response.hovered();
    let ink = native_navigation_link_ink(ui.tokens(), enabled, hovered);
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        crate::semibold_font(crate::UI_FONT_SIZE),
        ink,
    );
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    let underline = if hovered && !label.is_empty() {
        egui::Stroke::new(1_f32, ink)
    } else {
        egui::Stroke::NONE
    };
    ui.painter()
        .add(egui::epaint::TextShape::new(pos, galley, ink).with_underline(underline));
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Link, enabled, accessible_label)
    });
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

pub(crate) fn native_plain_link_ink(tokens: Tokens, enabled: bool) -> Color32 {
    if enabled {
        tokens.muted_foreground
    } else {
        tokens.ring
    }
}

/// The quiet link variant: the app uses it for a long value that owns its own
/// room (the relay account address, a file path).  Its underline is always
/// there, it reads in secondary ink at the row's own weight, and neither the
/// ink nor the decoration reacts to hover — the pointer cursor and the
/// underline are the link's whole feedback (AppKitControlViews.mm
/// `updateLinkAppearance`).
pub(crate) fn native_plain_link(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    label: &str,
    accessible_label: &str,
    enabled: bool,
    font_size: f32,
) -> egui::Response {
    ui.push_id(id_salt, |ui| {
        let ink = native_plain_link_ink(ui.tokens(), enabled);
        let mut job = egui::text::LayoutJob::simple_singleline(
            label.to_owned(),
            egui::FontId::proportional(font_size),
            ink,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(ui.available_width().max(0.));
        let galley = ui.painter().layout_job(job);
        let galley_elided = galley.elided;
        let width = galley.size().x;
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(width, (font_size + 9.).max(18.)),
            if enabled {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );
        let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5);
        let underline = if enabled && !label.is_empty() {
            egui::Stroke::new(1_f32, ink)
        } else {
            egui::Stroke::NONE
        };
        ui.painter()
            .with_clip_rect(rect)
            .add(egui::epaint::TextShape::new(pos, galley, ink).with_underline(underline));
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Link, enabled, accessible_label)
        });
        let response = if galley_elided {
            response.on_hover_text(label)
        } else {
            response
        };
        if enabled {
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            response
        }
    })
    .inner
}

pub(crate) fn native_checkbox(
    ui: &mut egui::Ui,
    value: &mut bool,
    label: &str,
    enabled: bool,
) -> egui::Response {
    let focused = window_focused(ui);
    let tokens = ui.tokens();
    let label_ink = if enabled {
        tokens.foreground
    } else {
        tokens.muted_foreground
    };
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), egui::FontId::proportional(13.), label_ink);
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(14. + 5. + galley.size().x, 22.),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let box_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 7., rect.center().y + 1.),
        Vec2::splat(14.),
    );
    if *value {
        let hovered = enabled && response.hovered();
        let fill = native_checkbox_fill(tokens, enabled, hovered, focused);
        ui.painter().rect_filled(box_rect, 4., fill);
        let stroke = egui::Stroke::new(
            1.6_f32,
            if enabled {
                if focused {
                    tokens.primary_foreground
                } else {
                    tokens.foreground
                }
            } else {
                tokens.muted_foreground
            },
        );
        ui.painter().line_segment(
            [
                egui::pos2(box_rect.left() + 3.2, box_rect.center().y + 0.2),
                egui::pos2(box_rect.center().x - 0.5, box_rect.bottom() - 3.2),
            ],
            stroke,
        );
        ui.painter().line_segment(
            [
                egui::pos2(box_rect.center().x - 0.5, box_rect.bottom() - 3.2),
                egui::pos2(box_rect.right() - 2.8, box_rect.top() + 3.2),
            ],
            stroke,
        );
    } else {
        ui.painter().rect(
            box_rect,
            4.,
            tokens.background,
            egui::Stroke::new(1_f32, tokens.input),
            egui::StrokeKind::Inside,
        );
    }
    ui.painter().galley(
        egui::pos2(
            rect.left() + 19.,
            rect.center().y + 1. - galley.size().y * 0.5,
        ),
        galley,
        label_ink,
    );
    if enabled && response.clicked() {
        *value = !*value;
    }
    response
}

pub(crate) fn native_checkbox_fill(
    tokens: Tokens,
    enabled: bool,
    hovered: bool,
    focused: bool,
) -> Color32 {
    if !enabled {
        tokens.muted
    } else if !focused {
        tokens.selected_unfocused()
    } else if hovered {
        tokens.primary_hover()
    } else {
        tokens.primary
    }
}

/// The shared radio row used by the relay-resource chooser.
///
/// The reference app draws this control itself (rather than using AppKit's
/// table-cell radio), so the compact 24 pt row and its 13 pt ring are the same
/// on every host.  In particular it has no hover wash: the ring is its whole
/// state feedback, and the text stays at the normal label ink even when the
/// row is disabled.
pub(crate) fn native_radio(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    let tokens = ui.tokens();
    let (border, dot) = native_radio_colors(tokens, enabled, selected);
    let ink = tokens.foreground;
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), egui::FontId::proportional(13.), ink);
    let width = ui.available_width().max(19. + galley.size().x);
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(width, 24.),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let box_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 6.5, rect.center().y),
        Vec2::splat(13.),
    );
    if selected {
        ui.painter().circle_filled(box_rect.center(), 3.5, dot);
    }
    ui.painter().rect_stroke(
        box_rect,
        6.5,
        egui::Stroke::new(1_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(rect.left() + 19., rect.center().y - galley.size().y * 0.5),
        galley,
        ink,
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::RadioButton, enabled, selected, label)
    });
    response
}

fn native_radio_colors(tokens: Tokens, enabled: bool, selected: bool) -> (Color32, Color32) {
    if !enabled {
        (tokens.muted, tokens.ring)
    } else if selected {
        (tokens.primary, tokens.primary)
    } else {
        (tokens.input, Color32::TRANSPARENT)
    }
}

fn native_icon_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    native_icon_button_sized(ui, label, enabled, 24.)
}

pub(crate) fn native_tight_button_width(ui: &egui::Ui, label: &str) -> f32 {
    let ink = ui.tokens().foreground;
    let width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), egui::FontId::proportional(13.), ink)
        .size()
        .x;
    (width + 20.).ceil().max(44.)
}

fn native_compact_button_width(label: &str) -> f32 {
    let text_width: f32 = label
        .chars()
        .map(|ch| {
            if ch.is_whitespace() {
                4.
            } else if ch as u32 > 0x024f {
                13.
            } else {
                7.5
            }
        })
        .sum();
    (32. + text_width * 1.15).ceil().max(72.)
}

fn native_icon_button_sized(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    size: f32,
) -> egui::Response {
    native_icon_button_state(ui, label, enabled, false, size)
}

fn native_icon_button_busy_sized(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    busy: bool,
    size: f32,
) -> egui::Response {
    native_icon_button_state(ui, label, enabled, busy, size)
}

fn native_icon_button_state(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    busy: bool,
    size: f32,
) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), sense);
    let tokens = ui.tokens();
    let fill = native_icon_button_fill(
        tokens,
        enabled,
        enabled && response.hovered(),
        enabled && response.is_pointer_button_down_on(),
    );
    ui.painter().rect_filled(rect, 5., fill);
    let ink = if enabled {
        tokens.foreground
    } else {
        tokens.muted_foreground
    };
    if busy {
        crate::spinner::paint(ui, rect.center(), crate::spinner::SIZE, ink);
    } else if let Some(icon) = match label {
        "⧉" => Some(&shadcn_egui::icons::lucide::COPY),
        "−" => Some(&shadcn_egui::icons::lucide::MINUS),
        "+" => Some(&shadcn_egui::icons::lucide::PLUS),
        "↻" => Some(&shadcn_egui::icons::lucide::REFRESH_CW),
        _ => None,
    } {
        shadcn_egui::components::icon::paint_icon(
            ui.painter(),
            egui::Rect::from_center_size(rect.center(), Vec2::splat(15.)),
            icon,
            ink,
            shadcn_egui::Theme::current(ui.ctx()).metrics.icon_stroke,
        );
    } else {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(15.),
            ink,
        );
    }
    if let Some(accessible) = native_icon_button_accessible_label(label, enabled, busy) {
        response.widget_info(|| {
            let mut info =
                egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, &accessible);
            info.label = Some(accessible.clone());
            info
        });
    }
    response
}

fn native_icon_button_accessible_label(label: &str, enabled: bool, busy: bool) -> Option<String> {
    if busy {
        return Some("…".to_owned());
    }
    if !enabled {
        return Some(label.to_owned());
    }
    match label {
        "−" => Some("删除".to_owned()),
        "⧉" => Some("复制".to_owned()),
        _ => None,
    }
}

fn native_icon_button_fill(tokens: Tokens, enabled: bool, hovered: bool, pressed: bool) -> Color32 {
    if !enabled {
        tokens.muted
    } else if pressed {
        tokens.control_pressed()
    } else if hovered {
        tokens.control_hover()
    } else {
        tokens.control()
    }
}

fn native_gray_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    native_compact_button(ui, label, NATIVE_GRAY_BUTTON_WIDTH, enabled, 13.)
}

pub(crate) fn native_compact_button(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    enabled: bool,
    font_size: f32,
) -> egui::Response {
    native_push_button(
        ui,
        label,
        Some(Vec2::new(width, 20.)),
        enabled,
        false,
        font_size,
        NativeButtonKind::Secondary,
        false,
    )
}

pub(crate) fn native_compact_button_busy(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    enabled: bool,
    busy: bool,
    font_size: f32,
) -> egui::Response {
    native_push_button(
        ui,
        label,
        Some(Vec2::new(width, 20.)),
        enabled,
        busy,
        font_size,
        NativeButtonKind::Secondary,
        true,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeButtonKind {
    Secondary,
    Primary,
    Destructive,
}

/// A fixed-size AppKit push button. Decision panels use 28 pt high buttons;
/// compact toolbar and footer actions use 20 pt buttons.
pub(crate) fn native_action_button(
    ui: &mut egui::Ui,
    label: &str,
    size: Vec2,
    enabled: bool,
    busy: bool,
    kind: NativeButtonKind,
) -> egui::Response {
    native_push_button(ui, label, Some(size), enabled, busy, 13., kind, true)
}

/// A button running its own action stays live while every sibling action is
/// disabled. Callers pair this with a re-entry guard so a second press is
/// ignored instead of repeating the work.
pub(crate) fn busy_action_enabled(own_busy: bool, other_busy: bool) -> bool {
    own_busy || !other_busy
}

fn native_push_button(
    ui: &mut egui::Ui,
    label: &str,
    requested_size: Option<Vec2>,
    enabled: bool,
    busy: bool,
    font_size: f32,
    kind: NativeButtonKind,
    truncate: bool,
) -> egui::Response {
    let tokens = ui.tokens();
    let font = egui::FontId::proportional(font_size);
    let auto_width = requested_size.is_none();
    let text_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), tokens.foreground)
        .size()
        .x;
    let requested_size = requested_size.map(|size| {
        if busy && truncate {
            Vec2::new(size.x.max(text_width + 36.), size.y)
        } else {
            size
        }
    });
    let size = requested_size.unwrap_or_else(|| {
        Vec2::new(
            (text_width + 20.).ceil().max(44.) + if busy { 16. } else { 0. },
            20.,
        )
    });
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let focused = window_focused(ui);
    let active = enabled || busy;
    let pressed = response.is_pointer_button_down_on();
    let (fill, ink) = native_button_colors(
        tokens,
        kind,
        active,
        focused,
        enabled && response.hovered(),
        enabled && pressed,
    );
    ui.painter().rect_filled(rect, 6., fill);
    if busy {
        let spinner_size = crate::spinner::SIZE;
        let gap = crate::spinner::GAP;
        let max_label_width = if truncate {
            (rect.width() - 16. - spinner_size - gap).max(0.)
        } else {
            f32::INFINITY
        };
        let galley = native_button_galley(ui, label, font, ink, max_label_width);
        let group_width = spinner_size
            + if label.is_empty() {
                0.
            } else {
                gap + galley.size().x
            };
        let left = rect.center().x - group_width / 2.;
        let spinner_center = egui::pos2(left + spinner_size / 2., rect.center().y);
        crate::spinner::paint(ui, spinner_center, crate::spinner::SIZE, ink);
        if !label.is_empty() {
            ui.painter().galley(
                egui::pos2(
                    left + spinner_size + gap,
                    rect.center().y - galley.size().y / 2.,
                ),
                galley,
                ink,
            );
        }
    } else if auto_width {
        ui.painter()
            .text(rect.center(), egui::Align2::CENTER_CENTER, label, font, ink);
    } else if truncate {
        let galley = native_button_galley(ui, label, font, ink, (rect.width() - 16.).max(0.));
        ui.painter().galley(
            egui::pos2(
                rect.center().x - galley.size().x / 2.,
                rect.center().y - galley.size().y / 2.,
            ),
            galley,
            ink,
        );
    } else {
        ui.painter()
            .text(rect.center(), egui::Align2::CENTER_CENTER, label, font, ink);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response
}

fn native_button_galley(
    ui: &egui::Ui,
    label: &str,
    font: egui::FontId,
    ink: Color32,
    max_width: f32,
) -> std::sync::Arc<egui::text::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, ink);
    if max_width.is_finite() {
        job.wrap = egui::text::TextWrapping {
            max_width,
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };
    }
    ui.painter().layout_job(job)
}

fn native_button_colors(
    tokens: Tokens,
    kind: NativeButtonKind,
    active: bool,
    focused: bool,
    hovered: bool,
    pressed: bool,
) -> (Color32, Color32) {
    match kind {
        NativeButtonKind::Secondary | NativeButtonKind::Destructive => {
            let fill = if !active {
                tokens.muted
            } else if pressed {
                tokens.control_pressed()
            } else if hovered {
                tokens.control_hover()
            } else {
                tokens.control()
            };
            let ink = if !active {
                tokens.muted_foreground
            } else if kind == NativeButtonKind::Destructive {
                tokens.destructive
            } else {
                tokens.foreground
            };
            (fill, ink)
        }
        NativeButtonKind::Primary => {
            let fill = if !active {
                tokens.muted
            } else if !focused {
                tokens.selected_unfocused()
            } else if pressed {
                tokens.primary_pressed()
            } else if hovered {
                tokens.primary_hover()
            } else {
                tokens.primary
            };
            let ink = if !active {
                tokens.muted_foreground
            } else if !focused {
                tokens.foreground
            } else {
                tokens.primary_foreground
            };
            (fill, ink)
        }
    }
}

/// An AppKit-style primary push button.
///
/// A busy button keeps its emphasized appearance and gains a leading spinner,
/// while ordinary unavailable actions fall back to the muted bezel.
pub(crate) fn native_primary_button(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    busy: bool,
) -> egui::Response {
    native_push_button(
        ui,
        label,
        None,
        enabled,
        busy,
        13.,
        NativeButtonKind::Primary,
        false,
    )
}

fn native_help_button(ui: &mut egui::Ui, tip: &str) -> egui::Response {
    let tokens = ui.tokens();
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(20.), egui::Sense::click());
    let center = rect.center();
    ui.painter()
        .circle_stroke(center, 7.5, egui::Stroke::new(1_f32, tokens.ring));
    ui.painter().text(
        center,
        egui::Align2::CENTER_CENTER,
        "?",
        egui::FontId::proportional(11.),
        tokens.muted_foreground,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Help"));
    egui::Popup::menu(&response).width(300.).show(|ui| {
        ui.label(tip);
    });
    response
}

fn native_picker<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected: impl Into<egui::WidgetText>,
    width: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    native_picker_sized(ui, id_salt, selected, width, 20., add)
}

fn native_picker_tall<R>(
    ui: &mut egui::Ui,
    id_salt: String,
    selected: impl Into<egui::WidgetText>,
    width: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    native_picker_sized(ui, id_salt, selected, width, 26., add)
}

fn native_picker_sized<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected: impl Into<egui::WidgetText>,
    width: f32,
    height: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = height;
        ui.spacing_mut().button_padding = Vec2::new(8., ((height - 18.) * 0.5).max(1.));
        crate::style_picker(ui);
        ui.spacing_mut().combo_width = width;
        egui::ComboBox::from_id_salt(id_salt)
            .selected_text(selected)
            .width(width)
            .truncate()
            .icon(native_picker_icon)
            .show_ui(ui, add)
            .inner
    })
    .inner
}

pub(crate) fn native_picker_icon(
    ui: &egui::Ui,
    rect: egui::Rect,
    _visuals: &egui::style::WidgetVisuals,
    _open: bool,
) {
    picker_chevron(ui, rect.center());
}

fn picker_chevron(ui: &egui::Ui, center: egui::Pos2) {
    shadcn_egui::components::icon::paint_icon(
        ui.painter(),
        egui::Rect::from_center_size(center, Vec2::splat(16.)),
        &shadcn_egui::icons::lucide::CHEVRON_DOWN,
        ui.tokens().muted_foreground,
        1.5,
    );
}

fn relay_snapshot_domain(snapshot: &Value) -> &Value {
    let domain = &snapshot["domains"]["relay_accounts"];
    if domain["state"]
        .as_object()
        .is_some_and(|state| !state.is_empty())
    {
        &domain["state"]
    } else {
        domain
    }
}

fn raw_relay_account<'a>(snapshot: &'a Value, id: &str) -> Option<&'a Value> {
    relay_snapshot_domain(snapshot)["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|account| text(&account["id"]) == id)
}

fn relay_pending_cleanups(snapshot: &Value) -> Vec<(String, String, String)> {
    let state = relay_snapshot_domain(snapshot);
    state["pending_cleanups"]
        .as_array()
        .or_else(|| state["pending_credential_cleanups"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let account_id = text(&row["account_id"]).to_owned();
            if account_id.is_empty() {
                return None;
            }
            let label = {
                let value = text(&row["label"]).trim();
                if value.is_empty() {
                    account_id.clone()
                } else {
                    value.to_owned()
                }
            };
            let kind = match text(&row["kind"]) {
                "credentials" | "session" | "password" | "login" => text(&row["kind"]).to_owned(),
                _ => "credentials".into(),
            };
            Some((account_id, label, kind))
        })
        .collect()
}

fn relay_probe_fingerprint(account: &Value) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        text(&account["login_status"]),
        account["password_saved"] == true,
        text(&account["login_failure"]),
        text(&account["login_failure_at"]),
        account["auto_grouping"] == true,
    )
}

fn relay_restore_payload(account: &Value, login_status: &str) -> Value {
    let label = {
        let label = text(&account["label"]).trim();
        if label.is_empty() || label.starts_with("http://") || label.starts_with("https://") {
            let origin = text(&account["origin"]).trim();
            origin
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or(origin)
                .to_owned()
        } else {
            label.to_owned()
        }
    };
    let status = if login_status.is_empty() {
        "unknown"
    } else {
        login_status
    };
    let mut payload = json!({
        "account_id": &account["id"],
        "type": &account["type"],
        "label": label,
        "origin": &account["origin"],
        "login_status": status,
    });
    let username = text(&account["username"]).trim();
    if !username.is_empty() {
        payload["username"] = json!(username);
    }
    payload
}

fn relay_restore_retry_payload(account: &Value) -> Value {
    let mut payload = relay_restore_payload(account, "unknown");
    payload["retry_limit_at"] = account["login_failure_at"].clone();
    payload
}

fn login_failure_message(failure: &str, english: bool) -> &'static str {
    match failure {
        "rejected" => {
            if english {
                "The station rejected automatic sign-in. Select Sign in to check your credentials or complete verification."
            } else {
                "中转站拒绝了自动登录。请点「去登录」检查账号密码或完成验证。"
            }
        }
        "session_limit" => {
            if english {
                "The station reported a full session list on the last sign-in. Automatic retries are paused. If you’ve freed a slot, select Retry sign-in."
            } else {
                "上次登录时，中转站报告会话数已满。自动重试已暂停；如果已腾出位置，可点「重试登录」。"
            }
        }
        "session_unconfirmed" => {
            if english {
                "The station did not accept the session from automatic sign-in. Select Sign in to continue."
            } else {
                "中转站未接受自动登录生成的会话。请点「去登录」。"
            }
        }
        "sync_waiting" => {
            if english {
                "Waiting for sign-in to sync."
            } else {
                "正在等待登录同步。"
            }
        }
        "sync_unavailable" => {
            if english {
                "Couldn't restore sign-in automatically; manual sign-in is still available."
            } else {
                "暂时无法自动恢复登录；不影响手动登录。"
            }
        }
        "unavailable" => {
            if english {
                "Automatic sign-in could not be confirmed. The app will wait before trying again."
            } else {
                "未能确认自动登录结果。应用会稍后再试。"
            }
        }
        _ => "",
    }
}

fn relay_status_label(
    account: &projection::RelayAccount,
    raw: Option<&Value>,
    checking: bool,
    signing: bool,
    english: bool,
) -> String {
    if signing {
        return if english { "Signing in" } else { "登录中" }.into();
    }
    if checking {
        return if english { "Checking" } else { "检测中" }.into();
    }
    if let Some(raw) = raw {
        let failure = text(&raw["login_failure"]);
        if matches!(failure, "sync_waiting" | "sync_unavailable" | "unavailable") {
            return if english { "Unverified" } else { "未确认" }.into();
        }
    }
    match account.login_status.as_str() {
        "signed_in" | "logged_in" | "ready" => if english { "Signed in" } else { "已登录" }.into(),
        "signed_out" => if english { "Signed out" } else { "未登录" }.into(),
        "expired" => if english { "Signed out" } else { "未登录" }.into(),
        "authorizing" | "signing_in" => if english { "Signing in" } else { "登录中" }.into(),
        "checking_login" => if english { "Checking" } else { "检测中" }.into(),
        other if !other.is_empty() && other != "unknown" => other.to_owned(),
        _ => if english { "Unverified" } else { "未确认" }.into(),
    }
}

fn relay_account_column_widths(
    rows: &[RelayAccountCell],
    measure: impl Fn(&str) -> f32,
) -> (f32, f32, f32) {
    let status = rows
        .iter()
        .map(|row| measure(&row.status) + 16.)
        .fold(56_f32, f32::max)
        .min(92.);
    let balance = rows
        .iter()
        .map(|row| measure(&row.balance) + 16.)
        .fold(56_f32, f32::max)
        .min(84.);
    let account_budget = (304. - status - balance).max(96.);
    let account = rows
        .iter()
        .map(|row| measure(&row.name) + 16.)
        .fold(96_f32, f32::max)
        .min(account_budget.min(208.));
    (account, status, balance)
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn auth_status_key(provider: &str, account: &str) -> String {
    format!("{provider}\u{1f}{account}")
}

#[cfg(test)]
fn auth_status_key_account(key: &str) -> &str {
    key.split_once('\u{1f}').map_or("", |(_, account)| account)
}

fn normalized_auth_status(raw: &str) -> &'static str {
    match raw {
        "signed_out" | "authorizing" | "signed_in" | "expired" | "error" | "unsupported" => {
            match raw {
                "signed_out" => "signed_out",
                "authorizing" => "authorizing",
                "signed_in" => "signed_in",
                "expired" => "expired",
                "error" => "error",
                _ => "unsupported",
            }
        }
        _ => "signed_out",
    }
}

fn effective_auth_status(account: &Value, cached: &Value) -> &'static str {
    let cached_status = text(&cached["auth_status"]);
    if !cached_status.is_empty() {
        return normalized_auth_status(cached_status);
    }
    let account_status = text(&account["auth_status"]);
    if !account_status.is_empty() {
        return normalized_auth_status(account_status);
    }
    normalized_auth_status(text(&account["status"]))
}

fn auth_status_label(status: &str, en: bool) -> &'static str {
    match status {
        "authorizing" => {
            if en {
                "Waiting for sign-in"
            } else {
                "正在等待登录"
            }
        }
        "signed_in" => {
            if en {
                "Signed in"
            } else {
                "已登录"
            }
        }
        "expired" => {
            if en {
                "Session expired"
            } else {
                "登录已过期"
            }
        }
        "error" => {
            if en {
                "Sign-in failed"
            } else {
                "登录失败"
            }
        }
        "unsupported" => {
            if en {
                "Sign-in is unavailable"
            } else {
                "暂不支持登录"
            }
        }
        _ => {
            if en {
                "Signed out"
            } else {
                "未登录"
            }
        }
    }
}

fn auth_challenge_provider_label(api: &Api, provider_id: &str) -> String {
    api.snapshot["domains"]["providers_models"]["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|provider| text(&provider["id"]) == provider_id)
        .map(|provider| {
            let display = text(&provider["display_name"]).trim();
            if display.is_empty() {
                let name = text(&provider["name"]).trim();
                if name.is_empty() {
                    "OpenAI".to_owned()
                } else {
                    name.to_owned()
                }
            } else {
                display.to_owned()
            }
        })
        .unwrap_or_else(|| "OpenAI".to_owned())
}

fn auth_account_display(account: &Value, en: bool) -> String {
    for key in ["auth_account", "account", "label"] {
        let value = text(&account[key]).trim();
        if !value.is_empty() {
            return value.to_owned();
        }
    }
    if en { "Account" } else { "账号" }.to_owned()
}

fn official_account_column_widths(
    rows: &[AuthAccountCell],
    measure: impl Fn(&str) -> f32,
) -> (f32, f32) {
    let status = rows
        .iter()
        .map(|row| (measure(&row.status) + 16.).ceil())
        .fold(56_f32, f32::max)
        .min(92.);
    let account_budget = (304. - status).max(96.).min(208.);
    let account = rows
        .iter()
        .map(|row| (measure(&row.name) + 16.).ceil())
        .fold(96_f32, f32::max)
        .min(account_budget);
    (account, status)
}

fn paint_truncated_cell(ui: &egui::Ui, rect: egui::Rect, label: &str, ink: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(
        label.to_owned(),
        egui::FontId::proportional(13.),
        ink,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() - 16.).max(0.));
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(rect.left() + 8., rect.center().y - galley.size().y / 2.),
        galley,
        ink,
    );
}

fn official_logout_copy(name: &str, en: bool) -> (String, String) {
    if en {
        (
            "Sign this account out?".to_owned(),
            format!(
                "{name} is removed from this provider. Requests that used it move to the remaining accounts."
            ),
        )
    } else {
        (
            "退出该账号的登录？".to_owned(),
            format!("{name} 将从该服务商下移除，原先走它的请求会转到其余账号。"),
        )
    }
}

fn display(v: &Value) -> String {
    match v {
        Value::Null => "默认".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
#[cfg(test)]
mod relay_key_panel_tests {
    use super::*;

    #[test]
    fn group_manager_opens_on_cached_rows_before_the_refresh_returns() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({
            "revision": 4,
            "domains": {"relay_accounts": {"accounts": [{
                "id": "account-a",
                "type": "newapi",
                "label": "Station account",
                "login_status": "signed_in",
                "groups": [{"id": "g1", "name": "Default", "multiplier": 1}],
                "resources": [{"id": "key-a", "name": "Primary", "enabled": true, "group_id": "g1"}]
            }]}}
        })
        .into();
        let accounts = projection::relay_accounts(&api.snapshot);
        let mut providers = Providers::default();
        providers.open_group_manager(&mut api, &accounts[0], true);
        assert!(providers.group.is_some());
        assert!(providers.group_refresh.is_some());
    }
}

#[cfg(test)]
mod native_button_tests {
    use super::*;
    use eframe::egui::{self, Event, PointerButton, Pos2, RawInput, Rect, vec2};

    #[test]
    fn appkit_push_button_colors_follow_default_secondary_and_destructive_states() {
        let tokens = light_tokens();
        assert_eq!(
            native_button_colors(tokens, NativeButtonKind::Primary, true, true, false, false,),
            (tokens.primary, tokens.primary_foreground)
        );
        assert_eq!(
            native_button_colors(tokens, NativeButtonKind::Primary, true, true, true, false,),
            (tokens.primary_hover(), tokens.primary_foreground)
        );
        assert_eq!(
            native_button_colors(tokens, NativeButtonKind::Primary, true, true, true, true,),
            (tokens.primary_pressed(), tokens.primary_foreground)
        );
        assert_eq!(
            native_button_colors(tokens, NativeButtonKind::Primary, true, false, false, false,),
            (tokens.selected_unfocused(), tokens.foreground)
        );
        assert_eq!(
            native_button_colors(tokens, NativeButtonKind::Primary, false, true, false, false,),
            (tokens.muted, tokens.muted_foreground)
        );
        assert_eq!(
            native_button_colors(
                tokens,
                NativeButtonKind::Destructive,
                true,
                true,
                false,
                false,
            ),
            (tokens.control(), tokens.destructive)
        );
    }

    #[test]
    fn icon_button_pressed_state_darkens_like_other_native_controls() {
        let tokens = light_tokens();
        assert_eq!(
            native_icon_button_fill(tokens, false, false, false),
            tokens.muted
        );
        assert_eq!(
            native_icon_button_fill(tokens, true, false, false),
            tokens.control()
        );
        assert_eq!(
            native_icon_button_fill(tokens, true, true, false),
            tokens.control_hover()
        );
        assert_eq!(
            native_icon_button_fill(tokens, true, true, true),
            tokens.control_pressed()
        );
    }

    #[test]
    fn glyph_button_accessibility_names_the_action() {
        assert_eq!(
            native_icon_button_accessible_label("−", true, false).as_deref(),
            Some("删除")
        );
        assert_eq!(
            native_icon_button_accessible_label("⧉", true, false).as_deref(),
            Some("复制")
        );
        assert_eq!(
            native_icon_button_accessible_label("−", false, false).as_deref(),
            Some("−")
        );
        assert_eq!(native_icon_button_accessible_label("+", true, false), None);
    }

    #[test]
    fn own_busy_action_stays_enabled_while_another_action_disables_it() {
        assert!(busy_action_enabled(true, false));
        assert!(busy_action_enabled(true, true));
        assert!(busy_action_enabled(false, false));
        assert!(!busy_action_enabled(false, true));
    }

    #[test]
    fn busy_icon_button_replaces_its_glyph_with_the_loading_icon() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let output = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(80., 60.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = native_icon_button_busy_sized(ui, "…", true, true, 22.);
                });
            },
        );
        let mut glyph = false;
        let mut loader = false;
        for clipped in &output.shapes {
            match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == "…" => glyph = true,
                egui::Shape::Mesh(_) => loader = true,
                _ => {}
            }
        }
        assert!(!glyph, "the pending glyph must not sit behind the spinner");
        assert!(loader);
    }

    #[test]
    fn enabled_busy_button_remains_pressable_and_disabled_busy_button_does_not() {
        fn click(enabled: bool) -> bool {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let rect = std::cell::Cell::new(Rect::NOTHING);
            let clicked = std::cell::Cell::new(false);
            let frame = |events: Vec<Event>| {
                let _ = ctx.run(
                    RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(220., 80.))),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let response = native_push_button(
                                ui,
                                "Save",
                                Some(vec2(100., 20.)),
                                enabled,
                                true,
                                13.,
                                NativeButtonKind::Primary,
                                true,
                            );
                            rect.set(response.rect);
                            clicked.set(clicked.get() || response.clicked());
                        });
                    },
                );
            };
            frame(Vec::new());
            let point = rect.get().center();
            frame(vec![Event::PointerMoved(point)]);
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
            clicked.get()
        }

        assert!(click(true));
        assert!(!click(false));
    }
}

#[cfg(test)]
mod native_radio_tests {
    use super::{light_tokens, native_radio, native_radio_colors};
    use eframe::egui::{self, Color32, Event, PointerButton, RawInput, Rect, Shape, pos2, vec2};

    #[test]
    fn radio_rows_keep_the_shared_twenty_four_point_geometry_and_choice_colors() {
        let tokens = light_tokens();
        assert_eq!(
            native_radio_colors(tokens, true, false),
            (tokens.input, Color32::TRANSPARENT)
        );
        assert_eq!(
            native_radio_colors(tokens, true, true),
            (tokens.primary, tokens.primary)
        );
        assert_eq!(
            native_radio_colors(tokens, false, true),
            (tokens.muted, tokens.ring)
        );

        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let bounds = std::cell::Cell::new(Rect::NOTHING);
        let output = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(340., 90.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = native_radio(ui, "Shared key", true, true);
                    bounds.set(response.rect);
                });
            },
        );
        let row = bounds.get();
        assert_eq!(row.height(), 24.);
        let mut ring = None;
        let mut dot = None;
        let mut label = None;
        for clipped in &output.shapes {
            match &clipped.shape {
                Shape::Rect(rect)
                    if (rect.rect.width() - 13.).abs() < 0.01
                        && (rect.rect.height() - 13.).abs() < 0.01 =>
                {
                    ring = Some((rect.stroke.color, rect.fill))
                }
                Shape::Circle(circle) if (circle.radius - 3.5).abs() < 0.01 => {
                    dot = Some(circle.fill)
                }
                Shape::Text(text) if text.galley.text() == "Shared key" => label = Some(text.pos.x),
                _ => {}
            }
        }
        assert_eq!(ring, Some((tokens.primary, Color32::TRANSPARENT)));
        assert_eq!(dot, Some(tokens.primary));
        assert_eq!(label, Some(row.left() + 19.));
    }

    #[test]
    fn radio_rows_accept_a_click_across_the_full_row_but_not_when_disabled() {
        fn clicked(enabled: bool) -> bool {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let bounds = std::cell::Cell::new(Rect::NOTHING);
            let clicked = std::cell::Cell::new(false);
            let frame = |events| {
                let _ = ctx.run(
                    RawInput {
                        screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(340., 90.))),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let response = native_radio(ui, "Shared key", false, enabled);
                            bounds.set(response.rect);
                            clicked.set(clicked.get() || response.clicked());
                        });
                    },
                );
            };
            frame(Vec::new());
            let point = pos2(bounds.get().right() - 8., bounds.get().center().y);
            frame(vec![Event::PointerMoved(point)]);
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
            clicked.get()
        }
        assert!(clicked(true), "the whole row is the press target");
        assert!(!clicked(false));
    }
}

#[cfg(test)]
mod native_navigation_link_tests {
    use super::native_navigation_link;
    use crate::SEMIBOLD_FAMILY;
    use eframe::egui::{self, CursorIcon, Event, FontFamily, RawInput, Rect, Shape, pos2, vec2};

    #[test]
    fn navigation_link_gains_accent_ink_underline_and_hand_cursor_only_on_hover() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let tokens = crate::theme::Tokens::from_context(&ctx);
        let link_rect = Rect::from_min_size(pos2(20., 16.), vec2(160., 28.));
        let outside = pos2(260., 90.);
        let inside = link_rect.center();

        let render = |pointer: egui::Pos2| {
            let output = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(300., 120.))),
                    events: vec![Event::PointerMoved(pointer)],
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = native_navigation_link(
                            ui,
                            link_rect,
                            "hover-test",
                            "Back to model",
                            "Back to model gpt-5",
                            true,
                        );
                    });
                },
            );
            let (ink, underline, family) = output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    Shape::Text(shape) if shape.galley.text() == "Back to model" => Some((
                        shape.fallback_color,
                        shape.underline,
                        shape.galley.job.sections[0].format.font_id.family.clone(),
                    )),
                    _ => None,
                })
                .expect("the navigation link title should be painted");
            (
                ink,
                underline.width,
                underline.color,
                family,
                output.platform_output.cursor_icon,
            )
        };

        let idle = render(outside);
        assert_eq!(idle.0, tokens.primary);
        assert_eq!(idle.1, 0.);
        assert_eq!(idle.3, FontFamily::Name(SEMIBOLD_FAMILY.into()));
        assert_eq!(idle.4, CursorIcon::Default);

        let hovered = render(inside);
        assert_eq!(hovered.0, tokens.primary_hover());
        assert_eq!(hovered.1, 1.);
        assert_eq!(hovered.2, hovered.0);
        assert_eq!(hovered.4, CursorIcon::PointingHand);

        let left = render(outside);
        assert_eq!(left.0, idle.0);
        assert_eq!(left.1, 0.);
        assert_eq!(left.4, CursorIcon::Default);
    }
}

#[cfg(test)]
mod native_plain_link_tests {
    use super::{light_tokens, native_plain_link, native_plain_link_ink};
    use eframe::egui::{self, CursorIcon, Event, FontFamily, RawInput, Rect, Shape, pos2, vec2};
    use std::cell::Cell;

    #[test]
    fn plain_link_keeps_secondary_ink_and_underline_on_hover_with_a_hand_cursor() {
        let tokens = light_tokens();
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let link_rect = Cell::new(Rect::NOTHING);

        let render = |enabled: bool, pointer: egui::Pos2| {
            let output = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(360., 120.))),
                    events: vec![Event::PointerMoved(pointer)],
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let response = native_plain_link(
                            ui,
                            "plain-link-test",
                            "account@example.com",
                            "Open the account dashboard",
                            enabled,
                            13.,
                        );
                        link_rect.set(response.rect);
                    });
                },
            );
            let (ink, underline, family) = output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    Shape::Text(shape) if shape.galley.text() == "account@example.com" => Some((
                        shape.fallback_color,
                        shape.underline,
                        shape.galley.job.sections[0].format.font_id.family.clone(),
                    )),
                    _ => None,
                })
                .expect("the plain link title should be painted");
            (
                ink,
                underline.width,
                underline.color,
                family,
                output.platform_output.cursor_icon,
            )
        };

        let outside = pos2(340., 110.);
        let idle = render(true, outside);
        assert_eq!(idle.0, tokens.muted_foreground);
        assert_eq!(idle.1, 1., "a plain link carries its underline at rest");
        assert_eq!(idle.2, idle.0);
        assert_eq!(
            idle.3,
            FontFamily::Proportional,
            "the plain link keeps the row weight"
        );
        assert_eq!(idle.4, CursorIcon::Default);

        let inside = link_rect.get().center();
        let hovered = render(true, inside);
        assert_eq!(hovered.0, idle.0, "the ink never reacts to hover");
        assert_eq!(hovered.1, idle.1);
        assert_eq!(hovered.4, CursorIcon::PointingHand);

        let disabled = render(false, inside);
        assert_eq!(disabled.0, tokens.ring);
        assert_eq!(disabled.1, 0., "a disabled link loses the underline");
        assert_eq!(disabled.4, CursorIcon::Default);

        assert_eq!(native_plain_link_ink(tokens, true), tokens.muted_foreground);
        assert_eq!(native_plain_link_ink(tokens, false), tokens.ring);
    }

    #[test]
    fn plain_link_shows_an_ellipsis_when_its_row_is_narrow() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let output = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(120., 80.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(80., 24.),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            native_plain_link(
                                ui,
                                "narrow-plain-link-test",
                                "a-very-long-relay-account@example.com",
                                "Open the account dashboard",
                                true,
                                13.,
                            );
                        },
                    );
                });
            },
        );
        let visible_text = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                Shape::Text(shape)
                    if shape.galley.text() == "a-very-long-relay-account@example.com" =>
                {
                    assert!(shape.galley.elided);
                    assert_eq!(shape.galley.rows.len(), 1);
                    Some(shape.galley.rows[0].text())
                }
                _ => None,
            })
            .expect("the account link should be painted");
        assert!(
            visible_text.ends_with('…'),
            "visible text was {visible_text:?}"
        );
    }
}

#[cfg(test)]
mod table_selection_tests {
    use super::{
        model_selection_after_click, table_row_widget_info, table_selected_fill, table_selected_ink,
    };
    use crate::theme::Tokens;
    use eframe::egui::{self, RawInput};

    #[test]
    fn selected_table_rows_use_the_light_menu_surface_in_both_focus_states() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let tokens = Tokens::from_context(&ctx);
        let observe = |focused| {
            let mut colors = None;
            let mut input = RawInput {
                focused,
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&input.viewport_id)
                .expect("root viewport")
                .focused = Some(focused);
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    colors = Some((
                        table_selected_fill(ui),
                        table_selected_ink(ui, true),
                        table_selected_ink(ui, false),
                    ));
                });
            });
            colors.expect("the table colors should be observed")
        };

        let expected = (
            tokens.menu_active(),
            tokens.menu_ink(true),
            tokens.foreground,
        );
        assert_eq!(observe(true), expected);
        assert_eq!(observe(false), expected);
    }

    #[test]
    fn model_rows_support_command_toggle_and_shift_range_selection() {
        let visible = ["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let selected = ["a".to_owned()].into_iter().collect();

        assert_eq!(
            model_selection_after_click(&visible, &selected, "a", "c", false, true),
            ["a", "b", "c"].into_iter().map(str::to_owned).collect()
        );
        assert_eq!(
            model_selection_after_click(&visible, &selected, "a", "c", true, false),
            ["a", "c"].into_iter().map(str::to_owned).collect()
        );
        assert_eq!(
            model_selection_after_click(&visible, &selected, "a", "c", true, true),
            ["a", "b", "c"].into_iter().map(str::to_owned).collect()
        );
        assert_eq!(
            model_selection_after_click(&visible, &selected, "a", "c", false, false),
            ["c"].into_iter().map(str::to_owned).collect()
        );
    }

    #[test]
    fn table_row_accessibility_describes_its_label_and_selection() {
        let info = table_row_widget_info(true, true, "model-a, provider-b, key-c, 1");
        assert_eq!(info.typ, egui::WidgetType::SelectableLabel);
        assert_eq!(info.label.as_deref(), Some("model-a, provider-b, key-c, 1"));
        assert_eq!(info.selected, Some(true));

        let unavailable = table_row_widget_info(false, false, "offline provider");
        assert!(!unavailable.enabled);
        assert_eq!(unavailable.selected, Some(false));
    }
}
