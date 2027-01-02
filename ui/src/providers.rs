use eframe::egui::{self, Color32, RichText, Vec2};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use crate::Api;
use crate::BoldText;
use crate::SemiboldText;
use crate::kit::{self, TABLE_HEADER_HEIGHT, TABLE_ROW_HEIGHT, table_frame};
use crate::relay::{GroupSheet, Relay};
use crate::settings::{SecretField, SecretOutcome};
use crate::theme::{ThemeTokens, Tokens};
use shadcn_egui::icons::lucide;

#[path = "providers/api_key_dialog.rs"]
mod api_key_dialog;
#[path = "providers/auth_challenge.rs"]
mod auth_challenge;
#[path = "providers/catalog.rs"]
mod catalog;
mod filter;
#[cfg(test)]
#[path = "providers/filter_ui_tests.rs"]
mod filter_ui_tests;
#[path = "providers/forms.rs"]
mod forms;
mod model_text;
#[path = "providers/probe.rs"]
mod probe;
#[path = "providers/projection.rs"]
mod projection;
mod route_inspector;
#[path = "providers/routes.rs"]
mod routes;
pub(crate) mod table;
pub(crate) mod viewport;
#[path = "providers/wizard.rs"]
mod wizard;
use api_key_dialog::{ApiKeyCreateDialog, ApiKeyDialogAction};
use auth_challenge::AuthChallenge;
use forms::{Confirm, Editor};
use probe::ProbePanel;
use wizard::Wizard;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestSource {
    Background,
    User,
}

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
    relay_resource_retry_at: BTreeMap<String, web_time::Instant>,
    relay_resource_requests: Vec<(u64, String)>,
    relay_restore: Option<(u64, String, RequestSource)>,
    auto_login_attempted: BTreeSet<String>,
    relay_probe_scope: String,
    cleanup_after_delete: Option<String>,
    delete_confirm_account: Option<String>,
    probe: ProbePanel,
    catalog: catalog::Catalog,
    wizard: Wizard,
    model_search: filter::ModelFilter,
    route_search: filter::ModelFilter,
    route_index: routes::RouteIndex,
    pending: Vec<u64>,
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
    model_index: table::ModelIndex,
    rate_column_fit: RateColumnFit,
    route_rows: table::Selection,
    selected_public: String,
    selected_key: String,
    selected_key_model: String,
    selected_account: String,
    integration_status: Option<Value>,
    integration_status_provider: String,
    integration_models: Option<std::sync::Arc<Value>>,
    integration_models_provider: String,
    integration_models_pending: Option<(u64, String)>,
    integration_requests: Vec<(u64, String, RequestSource)>,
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
    revealed_key: Option<String>,
    key_name_drafts: BTreeMap<String, (String, String)>,
    key_rows: table::Selection,
    pending_key_name: Option<(String, String)>,
    route_edit: routes::RouteEditState,
    public_edit: routes::PublicEditState,
    public_return_model: String,
    provider_source_model: String,
    provider_source_routes: bool,
    relay_projection: RelayProjectionCache,
    pending_model_name: String,
    open_provider: bool,
    open_routes: bool,
    mobile_provider_pane: MobileProviderPane,
    mobile_route_detail: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MobileProviderPane {
    #[default]
    Suppliers,
    Models,
    Detail,
}

impl MobileProviderPane {
    const ALL: [Self; 3] = [Self::Suppliers, Self::Models, Self::Detail];
}

fn mobile_pane_tabs<const N: usize>(
    ui: &mut egui::Ui,
    selected: usize,
    labels: [&str; N],
    enabled: [bool; N],
) -> usize {
    let mut next = selected;
    ui.horizontal(|ui| {
        let gap = 4.;
        ui.spacing_mut().item_spacing.x = gap;
        let width = (ui.available_width() - gap * (N - 1) as f32) / N as f32;
        for (index, label) in labels.into_iter().enumerate() {
            ui.add_enabled_ui(enabled[index], |ui| {
                let size = Vec2::new(width, crate::mobile::TARGET);
                let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
                let tokens = ui.tokens();
                if response.hovered() && index != selected {
                    ui.painter().rect_filled(
                        rect.shrink2(Vec2::new(2., 4.)),
                        8.,
                        tokens.control_hover(),
                    );
                }
                let ink = if index == selected {
                    tokens.foreground
                } else {
                    tokens.muted_foreground
                };
                let galley = ui.painter().layout_no_wrap(
                    label.to_owned(),
                    if index == selected {
                        crate::semibold_font(crate::UI_FONT_SIZE)
                    } else {
                        egui::FontId::proportional(crate::UI_FONT_SIZE)
                    },
                    ink,
                );
                ui.painter().with_clip_rect(rect.shrink(4.)).galley(
                    egui::pos2(
                        rect.center().x - galley.size().x * 0.5,
                        rect.center().y - galley.size().y * 0.5,
                    ),
                    galley,
                    ink,
                );
                if index == selected {
                    ui.painter().rect_filled(
                        egui::Rect::from_center_size(
                            egui::pos2(rect.center().x, rect.bottom() - 2.),
                            Vec2::new((width * 0.42).clamp(24., 56.), 2.),
                        ),
                        1.,
                        tokens.primary,
                    );
                }
                if response.has_focus() && !response.hovered() {
                    kit::focus_ring(ui, rect.shrink(2.), 8.);
                }
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        index == selected,
                        label,
                    )
                });
                if response.clicked() && index != selected {
                    // The old pane still renders this pass and handles lost_focus.
                    response.request_focus();
                    next = index;
                }
            });
        }
    });
    if next != selected {
        ui.ctx().request_repaint();
    }
    next
}

fn workbench_tool(
    ui: &mut egui::Ui,
    icon: &shadcn_egui::Icon,
    name: &str,
    enabled: bool,
) -> egui::Response {
    if crate::mobile::active(ui.ctx()) {
        kit::touch_tool(ui, icon, name, enabled)
    } else {
        kit::tool_button(ui, icon, name, enabled)
    }
}

/// The relay accounts and stations derived from the last snapshot, kept
/// across frames so the projection is rebuilt once per snapshot revision
/// instead of once per frame (twice per frame before).
#[derive(Default)]
struct RelayProjectionCache {
    source: std::sync::Weak<Value>,
    accounts: std::sync::Arc<Vec<projection::RelayAccount>>,
    stations: std::sync::Arc<Vec<projection::RelayStation>>,
}

impl RelayProjectionCache {
    /// The accounts and stations of `snapshot`, rebuilt only when the
    /// snapshot changes (a new revision or a new Arc). The result is shared
    /// by reference count so callers hold it without borrowing the page.
    fn refresh(
        &mut self,
        snapshot: &std::sync::Arc<Value>,
    ) -> (
        std::sync::Arc<Vec<projection::RelayAccount>>,
        std::sync::Arc<Vec<projection::RelayStation>>,
    ) {
        if !self.source.ptr_eq(&std::sync::Arc::downgrade(snapshot)) {
            let accounts = projection::relay_accounts(snapshot);
            let stations = projection::relay_stations(snapshot, &accounts);
            self.source = std::sync::Arc::downgrade(snapshot);
            self.accounts = std::sync::Arc::new(accounts);
            self.stations = std::sync::Arc::new(stations);
        }
        (
            std::sync::Arc::clone(&self.accounts),
            std::sync::Arc::clone(&self.stations),
        )
    }
}

/// The index already tracks the snapshot, provider, query and media filters.
/// Re-measure only when the visible rows or asynchronous catalogue change.
#[derive(Default)]
struct RateColumnFit {
    source: std::sync::Weak<table::ModelList>,
    catalogue: Option<std::sync::Weak<Value>>,
    widest: f32,
}

impl RateColumnFit {
    fn widest(
        &mut self,
        models: &std::sync::Arc<table::ModelList>,
        catalogue: Option<&std::sync::Arc<Value>>,
        measure: impl FnOnce() -> f32,
    ) -> f32 {
        let source = std::sync::Arc::downgrade(models);
        let current = catalogue.map(std::sync::Arc::downgrade);
        let same_catalogue = match (&self.catalogue, &current) {
            (None, None) => true,
            (Some(known), Some(latest)) => known.ptr_eq(latest),
            _ => false,
        };
        if !self.source.ptr_eq(&source) || !same_catalogue {
            self.widest = measure();
            self.source = source;
            self.catalogue = current;
        }
        self.widest
    }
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
    pub(crate) fn conceal_keys(&mut self, api: &mut Api) {
        self.sync_selected_key_secret(api, None);
        if let Some(sheet) = self.group.as_mut() {
            sheet.conceal(api);
        }
    }

    pub(crate) fn add_provider(&mut self) {
        self.wizard.open();
    }

    pub(crate) fn open_provider_wizard(&mut self) {
        if !self.wizard.is_open() {
            self.add_provider();
        }
    }

    pub(crate) fn take_open_provider(&mut self) -> bool {
        let open = std::mem::take(&mut self.open_provider);
        if open {
            self.mobile_provider_pane = MobileProviderPane::Detail;
        }
        open
    }

    pub(crate) fn take_open_routes(&mut self) -> bool {
        let open = std::mem::take(&mut self.open_routes);
        if open {
            self.mobile_route_detail = true;
        }
        open
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, api: &mut Api, page: &str) {
        let english = api.english();
        if page != "providers" {
            self.sync_selected_key_secret(api, None);
        } else if !ui.input(|i| i.viewport().focused.unwrap_or(i.focused)) {
            self.revealed_key = None;
        }
        self.relay.poll(api);
        self.poll_relay_actions(api, english, page);
        self.probe.poll(api);
        self.catalog.poll(api);
        self.poll_speed(api);
        for (key, field) in &mut self.key_secrets {
            match field.poll(api) {
                Some(SecretOutcome::Written) => {
                    api.notice(if english {
                        "Key saved."
                    } else {
                        "密钥已保存。"
                    });
                    self.key_name_drafts.remove(key);
                }
                Some(SecretOutcome::Failed) if field.changed() => {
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
        self.pending.retain(|id| api.take(*id).is_none());
        self.integration_requests.retain(|(id, provider, source)| {
            if let Some(result) = api.take(*id) {
                match result {
                    Ok(value) => {
                        let answer = operation_summary(value);
                        if *source == RequestSource::User
                            && answer["operation"] == "workbuddy_login"
                        {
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
                        self.integration_status = None;
                        self.integration_status_provider = provider.clone();
                        if *source == RequestSource::User {
                            api.error(error);
                        }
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
                    self.integration_models = Some(operation_summary(value).into());
                    self.integration_models_provider = provider;
                }
                Err(_) => {
                    self.integration_models = None;
                    self.integration_models_provider = provider;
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
                    Err(_) if method == "service_provider.auth_status" => {}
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
        let snapshot = api.live_snapshot();
        let providers = snapshot["domains"]["providers_models"]["providers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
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
        let mut draw = |ui: &mut egui::Ui| match page {
            "providers" => self.provider_workbench(ui, api, providers),
            "models" => self.public_models(ui, api, providers),
            _ => self.routes(ui, api, providers),
        };
        if !crate::mobile::active(ui.ctx()) {
            kit::WorkspaceLayout::show(ui, page, draw);
        } else if page == "models" {
            crate::scroll::PersistentVertical::new()
                .id_salt("mobile-public-models")
                .auto_shrink([false, false])
                .show(ui, draw);
        } else {
            draw(ui);
        }
        if let Some(mut editor) = self.editor.take()
            && editor.show(ui.ctx(), api)
        {
            self.editor = Some(editor);
        }
        if let Some(mut confirm) = self.confirm.take() {
            let (keep, pending) = confirm.show(ui.ctx(), api);
            if let Some(id) = pending {
                if confirm.action == "service_provider.auth_logout" {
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
            if sheet.show(ui.ctx(), api, english) {
                // A late resource refresh must not replace the next account's sheet.
                if let Some((id, _)) = self.group_refresh.take() {
                    api.discard_read(id);
                }
                self.pending_group_account = None;
            } else {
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
                    let id = api.save_relay_key("api_key.create", payload);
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
                Some(_) => (),
                None => self.api_key_create_request = Some(id),
            }
        }
        let resource_requests = std::mem::take(&mut self.relay_resource_requests);
        for (id, account_id) in resource_requests {
            match api.take(id) {
                Some(Ok(_)) => {
                    self.relay.clear_login_issue(&account_id);
                    api.refresh();
                }
                Some(Err(_)) => {
                    self.relay_resources_requested.remove(&account_id);
                    self.relay_resource_retry_at.insert(
                        account_id,
                        web_time::Instant::now() + std::time::Duration::from_secs(60),
                    );
                }
                None => self.relay_resource_requests.push((id, account_id)),
            }
        }
        if let Some((id, account_id, source)) = self.relay_restore.take() {
            match api.take(id) {
                Some(Ok(_)) => {
                    self.relay.clear_login_issue(&account_id);
                    if source == RequestSource::User {
                        api.notice(if english {
                            "Station session restored."
                        } else {
                            "站点登录态已恢复。"
                        });
                    }
                    api.refresh();
                }
                Some(Err(error)) => {
                    self.relay.mark_login_unconfirmed(&account_id, &error);
                    if source == RequestSource::User {
                        api.error(error);
                    }
                }
                None => self.relay_restore = Some((id, account_id, source)),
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
                            "API resources could not be loaded. Retrying automatically."
                        } else {
                            "无法加载 API 资源，稍后自动重试。"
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
        self.auto_probe_relay_accounts(api);
    }

    fn auto_probe_relay_accounts(&mut self, api: &mut Api) {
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
        let (all_accounts, stations) = self.relay_projection.refresh(&snapshot);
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

        if !api.is_web() {
            let recheck = relay_snapshot_domain(&snapshot)["session_recheck_seconds"]
                .as_f64()
                .filter(|value| *value >= 0.)
                .unwrap_or(60.);
            let mut restore_payload = None;
            for raw in &raw_accounts {
                let id = text(&raw["id"]).to_owned();
                let fingerprint = relay_probe_fingerprint(raw);
                if self.relay_checks.get(&id) != Some(&fingerprint) {
                    if let Some(status) = relay_check_status(raw, recheck) {
                        if self.relay_restore.is_some() || self.relay.login_in_flight() {
                            break;
                        }
                        self.relay_checks.insert(id, fingerprint);
                        restore_payload = Some(relay_restore_payload(raw, status));
                        break;
                    }
                }
            }
            if let Some(payload) = restore_payload {
                let account_id = text(&payload["account_id"]).to_owned();
                let password_saved = raw_accounts
                    .iter()
                    .find(|account| text(&account["id"]) == account_id)
                    .is_some_and(|account| {
                        account["remember_password"] == true && account["password_saved"] == true
                    });
                let request = if password_saved {
                    api.host("/host/relay/auto-login", json!({"account_id":account_id}))
                } else {
                    api.host("/host/relay/restore", payload)
                };
                self.relay_restore = Some((request, account_id, RequestSource::Background));
                api.context().request_repaint();
                return;
            }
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
                && matches!(text(&raw["resource_status"]), "idle" | "unavailable")
                && !self.relay_resources_requested.contains_key(id)
                && !self
                    .relay_resource_requests
                    .iter()
                    .any(|(_, account)| account == id)
                && self
                    .relay_resource_retry_at
                    .get(id)
                    .is_none_or(|due| web_time::Instant::now() >= *due)
            {
                self.relay_resources_requested
                    .insert(id.to_owned(), relay_probe_fingerprint(raw));
                let request = api.operation(
                    "relay_accounts",
                    "resources.refresh",
                    json!({"account_id": id, "force": false}),
                );
                self.relay_resource_requests.push((request, id.to_owned()));
                return;
            }
        }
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

    fn sync_selected_key_secret(&mut self, api: &mut Api, selected: Option<&str>) {
        if self.revealed_key.as_deref() != selected {
            self.revealed_key = None;
        }
        self.key_secrets.retain(|target, field| {
            if Some(target.as_str()) == selected || field.has_pending_edit() {
                true
            } else {
                field.discard_prefilled(api);
                false
            }
        });
    }

    fn provider_row_changed(&mut self, id: String) {
        if !id.is_empty() {
            self.selected_provider = id;
            self.selected_model.clear();
            self.selected_key_model.clear();
            self.selected_models.clear();
            self.model_rows.clear();
            self.selected_public.clear();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }
    }

    fn model_row_changed(
        &mut self,
        id: String,
        models: &[Value],
        key_choices: &[projection::CredentialChoice],
    ) {
        self.selected_model = id;
        self.selected_models.clone_from(&self.model_rows.selected);
        self.selected_key_model.clear();
        if let Some(model) = models
            .iter()
            .find(|model| text(&model["id"]) == self.selected_model)
        {
            self.selected_key_model = model_selection_signature(model);
            if let Some(choice) = model_key_choice(model, key_choices) {
                self.selected_key.clone_from(&choice.id);
            }
        }
        self.provider_source_model.clear();
        self.provider_source_routes = false;
    }

    fn provider_workbench(&mut self, ui: &mut egui::Ui, api: &mut Api, providers: &[Value]) {
        let en = api.english();
        let Some(provider) = providers
            .iter()
            .find(|provider| text(&provider["id"]) == self.selected_provider)
        else {
            self.sync_selected_key_secret(api, None);
            self.provider_list(ui, api);
            return;
        };
        let (all_accounts, stations) = self.relay_projection.refresh(&api.snapshot);
        let station = projection::provider_station(provider, &stations);
        if self.inspected_provider != self.selected_provider {
            self.revealed_key = None;
            self.inspected_provider.clone_from(&self.selected_provider);
            self.selected_auth_account.clear();
            self.inspector_name_dirty = false;
            self.inspector_endpoint_dirty = false;
        }
        if !self.inspector_name_dirty {
            self.inspector_name = station
                .as_ref()
                .map(|station| {
                    provider["pending_station"]["name"]
                        .as_str()
                        .unwrap_or(&station.name)
                        .to_owned()
                })
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| text(&provider["display_name"]).to_owned());
        }
        if !self.inspector_endpoint_dirty {
            self.inspector_endpoint = station
                .as_ref()
                .map(|station| {
                    provider["pending_station"]["origin"]
                        .as_str()
                        .unwrap_or(&station.origin)
                        .to_owned()
                })
                .filter(|origin| !origin.is_empty())
                .or_else(|| service_base_url(text(&provider["auth_kind"])).map(str::to_owned))
                .unwrap_or_else(|| text(&provider["endpoint"]).to_owned());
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
        if let Some((provider_id, name)) = &self.pending_key_name
            && provider_id == &self.selected_provider
            && let Some(choice) = key_choices
                .iter()
                .find(|choice| choice.kind == "independent" && choice.name == *name)
        {
            self.selected_key.clone_from(&choice.id);
            self.pending_key_name = None;
        }
        if !key_choices
            .iter()
            .any(|choice| choice.id == self.selected_key)
        {
            self.selected_key = key_choices
                .first()
                .map_or_else(String::new, |choice| choice.id.clone());
        }
        self.key_rows.sync(&self.selected_key);
        if !station_accounts
            .iter()
            .any(|account| account.id == self.selected_account)
        {
            self.selected_account = station_accounts
                .first()
                .map(|account| account.id.clone())
                .unwrap_or_default();
        }
        if !self.provider_source_model.is_empty()
            && !models
                .iter()
                .any(|model| text(&model["id"]) == self.provider_source_model)
        {
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }
        let slots = projection::key_slots(provider);
        let model_list = self.model_index.get(
            &api.snapshot,
            provider,
            &self.model_search,
            &slots,
            self.model_search.media(),
        );
        // Keep the inspector and bulk actions on exactly the same rows as the
        // table. Losing the active row returns to the provider, not another route.
        self.selected_models
            .retain(|id| model_list.ids.contains(id));
        if !self.selected_model.is_empty() && !model_list.ids.contains(&self.selected_model) {
            self.selected_model.clear();
            self.model_rows.clear();
            self.selected_models.clear();
        }
        let selected_model = models
            .iter()
            .find(|model| text(&model["id"]) == self.selected_model);
        let selection_signature =
            selected_model.map_or_else(String::new, model_selection_signature);
        if self.selected_key_model != selection_signature {
            self.selected_key_model = selection_signature;
            if let Some(model) = selected_model
                && let Some(choice) = model_key_choice(model, &key_choices)
            {
                self.selected_key.clone_from(&choice.id);
            }
        }
        // Slot ids are local to a provider. Use the same target as the read/write lease.
        let target = key_choices
            .iter()
            .find(|choice| choice.id == self.selected_key)
            .map(|choice| choice.secret_target.as_str());
        let mobile = crate::mobile::active(ui.ctx());
        let mut next_pane = self.mobile_provider_pane;
        if mobile && self.mobile_provider_pane != MobileProviderPane::Suppliers {
            let labels = if en {
                ["Providers", "Models", "Details"]
            } else {
                ["供应商", "模型", "详情"]
            };
            next_pane = MobileProviderPane::ALL
                [mobile_pane_tabs(ui, self.mobile_provider_pane as usize, labels, [true; 3])];
            ui.add_space(4.);
        }
        self.sync_selected_key_secret(
            api,
            if !mobile || self.mobile_provider_pane == MobileProviderPane::Detail {
                target
            } else {
                None
            },
        );
        self.model_rows.sync(&self.selected_model);
        self.provider_rows.sync(&self.selected_provider);
        let busy = api.busy || api.committing;
        let panes = if mobile {
            let size = ui.available_size();
            kit::WorkspaceLayout {
                list: size,
                inspector: size,
                stacked: true,
            }
        } else {
            kit::WorkspaceLayout::new(ui.available_size())
        };
        let (supplier_width, model_width) = if mobile {
            (panes.list.x, panes.list.x)
        } else {
            let supplier = if en { 132. } else { 116. };
            (supplier, (panes.list.x - supplier - 8.).max(156.))
        };
        let inspector_width = panes.inspector.x;
        let supplier_visible =
            !mobile || self.mobile_provider_pane == MobileProviderPane::Suppliers;
        let models_visible = !mobile || self.mobile_provider_pane == MobileProviderPane::Models;
        let inspector_visible = !mobile || self.mobile_provider_pane == MobileProviderPane::Detail;
        let tool_size = if mobile {
            crate::mobile::TARGET
        } else {
            kit::TOOL_SIZE
        };
        ui.with_layout(panes.layout(), |ui| {
            ui.spacing_mut().item_spacing.x = 0.;
            if panes.stacked { ui.spacing_mut().item_spacing.y = 0.; }
            if supplier_visible || models_visible {
            ui.allocate_ui_with_layout(
                panes.list,
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    let height = (ui.available_height() - ui.spacing().item_spacing.y).max(if mobile { 0. } else { 180. });
                    ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.;
            if supplier_visible {
            ui.allocate_ui_with_layout(Vec2::new(supplier_width,height),egui::Layout::top_down(egui::Align::LEFT),|ui| {
                ui.horizontal(|ui| {
                        let heading = egui::Label::new(RichText::new(if en { "Providers" } else { "供应商" }).semibold()).truncate();
                        if mobile {
                            let room = (ui.available_width() - 2. * (tool_size + 4.)).max(1.);
                            ui.add_sized([room, tool_size], heading);
                        } else {
                            ui.add(heading);
                        }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.;
                        if !self.selected_provider.is_empty()
                            && workbench_tool(ui, &lucide::MINUS, if en { "Delete provider" } else { "删除供应商" }, true).clicked()
                        {
                            let action = if is_login_provider(provider) { "service_provider.delete" } else { "provider.delete" };
                            self.confirm=Some(Confirm::new(provider_delete_message.clone(),action,json!({"provider_id":self.selected_provider})));
                        }
                        if workbench_tool(ui, &lucide::PLUS, if en { "Add provider" } else { "添加供应商" }, !busy).clicked()
                        {
                            // A provider needs an endpoint and credentials. Reuse the
                            // setup flow instead of applying an incomplete global draft.
                            self.add_provider();
                        }
                    });
                });
                    let table_height = if mobile {
                        (height - tool_size - 4. - ui.spacing().item_spacing.y)
                            .max(0.)
                            .min(TABLE_HEADER_HEIGHT + providers.len() as f32 * crate::mobile::TARGET + 2.)
                    } else {
                        (height - 24. - ui.spacing().item_spacing.y).max(150.)
                    };
                ui.add_space(4.);
                table_frame(ui, |ui| {
                    let body_height = (table_height - TABLE_HEADER_HEIGHT - 2.).max(if mobile { 0. } else { 120. });
                    let row_height = if mobile { crate::mobile::TARGET } else { TABLE_ROW_HEIGHT };
                    ui.set_min_width(supplier_width - 2.);
                    ui.set_max_width(supplier_width - 2.);
                    ui.set_min_height((table_height - 2.).max(0.));
                    ui.spacing_mut().item_spacing.y = 0.;
                    let width = ui.available_width();
                    let title = if en { format!("Name ({})", providers.len()) } else { format!("名称（{}）", providers.len()) };
                    kit::table_header(ui, width, [(title.as_str(), width)]);
                    let ids: Vec<_> = providers.iter().map(|row| text(&row["id"]).to_owned()).collect();
                    crate::scroll::PersistentVertical::new().id_salt("provider-workbench-suppliers").auto_shrink([false, false]).min_scrolled_height(body_height).max_height(body_height).show_rows(ui, row_height, providers.len(), |ui,visible| {
                        if let Some(id) = self.provider_rows.keyboard(ui, &ids, "provider-table") {
                            self.provider_row_changed(id);
                        }
                        self.provider_rows.reveal_virtual(ui, &ids, visible.start, row_height);
                        for i in visible {
                            let row = &providers[i];
                            let id = &ids[i];
                            let selection = self.provider_rows.row_selection(id);
                            let (rect,response) = kit::table_row(ui, row_height, selection, text(&row["display_name"]));
                            let alert = row["models"].as_array().is_some_and(|models| models.iter().any(|model| table::needs_attention(model, en)));
                            let ink = table::ink(ui, selection.is_selected(), row["enabled"] == false, alert);
                            table::cell(ui, &response, rect.left()+8., rect.right(), text(&row["display_name"]), ink);
                            if self.provider_rows.row(ui, &response, id, "provider-table") {
                                let next = self.provider_rows.click(&ids, id, table::click_modifiers(ui));
                                self.provider_row_changed(next);
                                if mobile {
                                    next_pane = MobileProviderPane::Models;
                                    ui.ctx().request_repaint();
                                }
                            }
                        }
                    });
                });
            });
            }
            if supplier_visible && models_visible {
                ui.add_space(8.);
            }
            if models_visible {
            ui.allocate_ui_with_layout(Vec2::new(model_width,height),egui::Layout::top_down(egui::Align::LEFT),|ui|{
                ui.horizontal(|ui|{
                    ui.spacing_mut().item_spacing.x = 6.;
                    let heading = if mobile {
                        text(&provider["display_name"]).to_owned()
                    } else if en {
                        "Models".to_owned()
                    } else {
                        "模型".to_owned()
                    };
                    let header_room = (ui.available_width() - 3. * (tool_size + 6.)).max(1.);
                    let heading = egui::Label::new(RichText::new(heading).semibold()).truncate();
                    if mobile {
                        ui.add_sized([header_room, tool_size], heading);
                    } else {
                        ui.add(heading);
                    }
                    if !mobile && model_width >= 220. {
                        let visible = model_list.ids.len();
                        let total = models.len();
                        let hidden = &model_list.hidden_media;
                        let mut details = Vec::new();
                        if hidden.images > 0 {
                            details.push(if en { format!("{} image", hidden.images) } else { format!("{} 个生图", hidden.images) });
                        }
                        if hidden.audio > 0 {
                            details.push(if en { format!("{} audio", hidden.audio) } else { format!("{} 个音频", hidden.audio) });
                        }
                        if hidden.video > 0 {
                            details.push(if en { format!("{} video", hidden.video) } else { format!("{} 个视频", hidden.video) });
                        }
                        let summary = if visible < total {
                            if en { format!("({visible}/{total})") } else { format!("{visible}/{total} 个") }
                        } else if en { format!("({total})") } else { format!("{total} 个") };
                        let count = if details.is_empty() {
                            summary.clone()
                        } else if en {
                            format!("{summary} · hidden {}", details.join(", "))
                        } else {
                            format!("{summary} · 隐藏 {}", details.join("、"))
                        };
                        let response = ui.add(egui::Label::new(RichText::new(count).size(kit::CAPTION_SIZE).color(ui.tokens().muted_foreground)).truncate());
                        if !details.is_empty() {
                            kit::tooltip(ui, &response, &if en { format!("Hidden by type filter: {}", details.join(", ")) } else { format!("类型筛选隐藏：{}", details.join("、")) });
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.selected_model.is_empty()
                            && workbench_tool(ui, &lucide::MINUS, if en { "Delete selected models" } else { "删除所选模型" }, true).clicked()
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
                            && workbench_tool(ui, &lucide::COPY, if en { "Duplicate model" } else { "复制模型" }, !busy).clicked()
                            && models.iter().any(|model| text(&model["id"]) == self.selected_model)
                        {
                            self.pending.push(api.dispatch_live(
                                "model.duplicate",
                                json!({
                                    "provider_id": self.selected_provider,
                                    "model_id": self.selected_model,
                                }),
                            ));
                        }
                        let base = if en { "New model" } else { "新建模型" };
                        if workbench_tool(ui, &lucide::PLUS, if en { "Add model" } else { "添加模型" }, !busy).clicked()
                        {
                            self.model_search.clear();
                            self.sync_media_filters(ui.ctx(), filter::MediaFilter::default());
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
                            self.pending.push(api.dispatch_live(
                                "model.add",
                                json!({
                                    "provider_id": self.selected_provider,
                                    "model": model_payload,
                                }),
                            ));
                        }
                    });
                });
                let table_height = if mobile {
                    let content_height = (model_list.rows.len() as f32 * crate::mobile::TARGET).max(96.);
                    (height - tool_size - crate::mobile::TARGET - 8. - 2. * ui.spacing().item_spacing.y)
                        .max(0.)
                        .min(TABLE_HEADER_HEIGHT + content_height + 2.)
                } else {
                    (height - 50. - 2. * ui.spacing().item_spacing.y).max(130.)
                };
                ui.add_space(4.);
                table_frame(ui, |ui| {
                    let body_height = (table_height - TABLE_HEADER_HEIGHT - 2.).max(if mobile { 0. } else { 120. });
                    ui.set_min_width(model_width - 2.);
                    ui.set_max_width(model_width - 2.);
                    ui.set_min_height((table_height - 2.).max(0.));
                    ui.spacing_mut().item_spacing.y = 0.;
                    let width = ui.available_width();
                    let integration_models = self.integration_models.clone()
                        .filter(|_| self.integration_models_provider == self.selected_provider);
                    // Keep the last digit clear of the floating scroll handle.
                    // Measure the actual digits (×0.88 is wider than ×0.13).
                    let integration = integration_models.as_deref();
                    let widest = self.rate_column_fit.widest(
                        &model_list,
                        integration_models.as_ref(),
                        || {
                            let ink = ui.tokens().foreground;
                            model_list
                                .rows
                                .iter()
                                .filter_map(|row| match row {
                                    table::ModelRow::Item(index) => model_rate(
                                        &models[*index],
                                        &slots,
                                        &provided_rows,
                                        integration,
                                    )
                                    .map(rate_text),
                                    table::ModelRow::Group(_) => None,
                                })
                                .map(|rate| {
                                    ui.painter()
                                        .layout_no_wrap(
                                            rate,
                                            egui::FontId::proportional(crate::UI_FONT_SIZE),
                                            ink,
                                        )
                                        .size()
                                        .x
                                })
                                .fold(0_f32, f32::max)
                        },
                    );
                    let columns = table::ModelColumns::new(width, widest, en).stack_names(mobile);
                    columns.header(ui, en);
                    let row_height = if mobile { crate::mobile::TARGET } else { columns.row_height() };
                    let visible_model_ids = &model_list.ids;
                    if model_list.rows.is_empty() {
                        if let Some(error) = &model_list.error {
                            ui.colored_label(ui.tokens().destructive, error);
                            return;
                        }
                        let message = match (models.is_empty(), en) {
                            (true,true) => "No models", (true,false) => "暂无模型",
                            (false,true) => "No matches. Check the search and type filters.",
                            (false,false) => "没有匹配的模型，请检查搜索词和类型筛选。",
                        };
                        kit::empty_state(ui, message, false);
                        return;
                    }
                    crate::scroll::PersistentVertical::new().id_salt(("provider-workbench-models", text(&provider["id"]))).auto_shrink([false, false]).min_scrolled_height(body_height).max_height(body_height).show_rows(ui, row_height, model_list.rows.len(), |ui, visible| {
                        if let Some(id) = self.model_rows.keyboard(ui, visible_model_ids, "model-table") {
                            self.model_row_changed(id, models, &key_choices);
                        }
                        self.model_rows.reveal_mapped(ui, visible.start, row_height, |active| {
                            model_list.rows.iter().position(|row| matches!(row, table::ModelRow::Item(index) if text(&models[*index]["id"]) == active))
                        });
                        for row in visible {
                            match &model_list.rows[row] {
                                table::ModelRow::Group(group_id) => {
                                    let key = projection::model_group_label(group_id, provider, &slots, &provided_rows, &station_accounts, en);
                                    kit::group_row(ui, &key, row_height);
                                }
                                table::ModelRow::Item(index) => {
                                    let model = &models[*index];
                                    let id = text(&model["id"]);
                                    let upstream = text(&model["upstream_model"]);
                                    let public = text(&model["model_name"]);
                                    let selection = self.model_rows.row_selection(id);
                                    let rate = model_rate(model, &slots, &provided_rows, integration).map(rate_text).unwrap_or_default();
                                    let (_, response) = kit::table_row(ui, row_height, selection, format!("{upstream}, {public}, {rate}"));
                                    let secondary = provider["enabled"] == false || !table::model_enabled(model);
                                    let row_ink = table::ink(ui, selection.is_selected(), secondary, table::needs_attention(model, en));
                                    columns.cells(ui, &response, upstream, public, &rate, row_ink);
                                    if self.model_rows.row(ui, &response, id, "model-table") {
                                        let next = self.model_rows.click(visible_model_ids, id, table::click_modifiers(ui));
                                        self.model_row_changed(next, models, &key_choices);
                                        if mobile && !self.selected_model.is_empty() {
                                            next_pane = MobileProviderPane::Detail;
                                            ui.ctx().request_repaint();
                                        }
                                    }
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
                    let fetch = kit::Button::secondary(fetch_label).icon(&lucide::DOWNLOAD);
                    let fetch = if mobile { fetch.height(crate::mobile::TARGET) } else { fetch };
                    let fetch_width = fetch.measured_width(ui).max(76.);
                    // Give a long key name room without stretching the picker
                    // across the rest of a wide model column.
                    let picker_font = egui::TextStyle::Button.resolve(ui.style());
                    let key_text_width = ui
                        .painter()
                        .layout_no_wrap(
                            selected_key.clone(),
                            picker_font,
                            ui.tokens().foreground,
                        )
                        .size()
                        .x;
                    let available_width = (model_width - fetch_width - 12.).max(64.);
                    let picker_width = (key_text_width
                        + 2. * 8.
                        + ui.spacing().icon_spacing
                        + ui.spacing().icon_width)
                        .clamp(64., available_width.min(400.));
                    ui.spacing_mut().item_spacing.x = 0.;
                    if !is_login_provider(provider) {
        native_picker_sized(
            ui,
            ("provider-selected-key", self.selected_provider.as_str()),
            selected_key,
            picker_width,
            if mobile {
                crate::mobile::TARGET
            } else {
                crate::form::INPUT_HEIGHT
            },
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
                    }
                    let fetching = self.catalog.fetching();
                    let enabled = kit::busy_action_enabled(
                        fetching,
                        api.busy || api.committing,
                    );
                    if fetch.width(fetch_width).enabled(enabled).busy(fetching).show(ui).clicked()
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
            }
                    });
                },
            );
            }
            if !mobile {
                ui.add_space(kit::PANEL_GAP);
            }
            if inspector_visible {
            ui.allocate_ui_with_layout(panes.inspector,egui::Layout::top_down(egui::Align::LEFT),|ui|{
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
                                        format!("供应商：{}", text(&provider["display_name"]))
                                    })
                                    .semibold()
                                    .color(ui.tokens().accent_foreground),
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
                let mut enabled = provider["enabled"] != false;
                let was_enabled = enabled;
                ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), 24.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    native_checkbox(ui, &mut enabled, if en { "Enabled" } else { "启用" }, true);
                });
                ui.add_space(3.);
                if enabled != was_enabled {
                    let request = if is_login_provider(provider) {
                        api.dispatch_live(
                            "service_provider.patch",
                            json!({"provider_id":self.selected_provider,"provider":{"enabled":enabled}}),
                        )
                    } else {
                        api.dispatch_live(
                            "provider.patch",
                            json!({"provider_id":self.selected_provider,"changes":{"enabled":enabled}}),
                        )
                    };
                    self.pending.push(request);
                }
                ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.;
                        native_field_label(ui, if en { "Provider name" } else { "供应商名称" }, label_width, 26.);
                        let field_width = ui.available_width();
                        let response = native_input(ui, &mut self.inspector_name, field_width, Some("provider-inspector-name"), true);
                        self.inspector_name_dirty |= response.changed();
                        if response.lost_focus() && self.inspector_name_dirty && !self.inspector_name.trim().is_empty() {
                            self.pending.push(if let Some(station) = &station {
                                api.dispatch_live(
                                    "provider.relay_station_update",
                                    json!({
                                        "id":station.id,
                                        "name":self.inspector_name.trim(),
                                        "origin":self.inspector_endpoint.trim(),
                                        "type":station.kind,
                                    }),
                                )
                            } else if is_login_provider(provider) {
                                api.dispatch_live(
                                    "service_provider.patch",
                                    json!({
                                        "provider_id":self.selected_provider,
                                        "provider":{"name":self.inspector_name.trim()},
                                    }),
                                )
                            } else {
                                api.dispatch_live(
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
                                    api.dispatch_live(
                                        "provider.relay_station_update",
                                        json!({
                                            "id":station.id,
                                            "name":self.inspector_name.trim(),
                                            "origin":self.inspector_endpoint.trim(),
                                            "type":station.kind,
                                        }),
                                    )
                                } else {
                                    api.dispatch_live(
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
                        && !self.integration_requests.iter().any(|(_, provider, _)| provider == &self.selected_provider)
                    {
                        let id = api.operation(
                            "providers_models",
                            status_method,
                            json!({"provider":integration_provider}),
                        );
                        self.integration_requests.push((id, self.selected_provider.clone(), RequestSource::Background));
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
                            if kit::tool_button(ui, &lucide::REFRESH_CW, if en { "Refresh" } else { "刷新" }, true).clicked() {
                                let id = api.operation(
                                    "providers_models",
                                    status_method,
                                    json!({"provider":integration_provider,"refresh":workbuddy}),
                                );
                                self.integration_requests.push((id, self.selected_provider.clone(), RequestSource::User));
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
                        if kit::Button::primary(label).show(ui).clicked()
                        {
                            let id = api.operation(
                                "providers_models",
                                "workbuddy_login",
                                json!({"provider":integration_provider}),
                            );
                            self.integration_requests
                                .push((id, self.selected_provider.clone(), RequestSource::User));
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
                            let enabled = kit::busy_action_enabled(
                                fetching,
                                api.busy || api.committing,
                            );
                            if kit::Button::secondary(read_label).icon(&lucide::DOWNLOAD)
                                .enabled(enabled).busy(fetching).show(ui).clicked()
                                && !fetching
                            {
                                self.catalog.open(
                                    &self.selected_provider,
                                    wizard::provider_service_channel(auth_kind, text(&provider["channel"])),
                                    "",
                                );
                            }
                            let refresh_label = if en { "Refresh" } else { "刷新" };
                            if kit::Button::secondary(refresh_label).show(ui).clicked()
                            {
                                let id = api.operation(
                                    "providers_models",
                                    status_method,
                                    json!({"provider":integration_provider}),
                                );
                                self.integration_status_provider.clear();
                                self.integration_requests.push((id, self.selected_provider.clone(), RequestSource::User));
                            }
                        });
                    }
                }
                if auth_kind == "openai_login" {
                    self.official_accounts_section(ui, api, provider, en);
                }
                if is_login_provider(provider) {
                    return;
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
                    || self.api_key_create_request.is_some();
                let create_key_account = api_key_dialog::create_account(
                    selected_choice.as_ref(),
                    &station_accounts,
                );
                ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), 22.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(if en { "Keys" } else { "密钥" }).bold_weight()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.;
                        let can_delete =
                            projection::key_delete_enabled(selected_choice.as_ref());
                        let delete_enabled = can_delete && !controls_busy;
                        if kit::tool_button(ui, &lucide::MINUS, if en { "Delete key" } else { "删除密钥" }, delete_enabled).clicked()
                            && let Some(choice) = selected_choice.as_ref()
                        {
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
                                "provider.key_delete",
                                json!({
                                    "provider_id": self.selected_provider,
                                    "name": choice.name,
                                }),
                            ));
                        }
                        if kit::tool_button(ui, &lucide::PLUS, if en { "Add key" } else { "添加密钥" }, !controls_busy).clicked()
                        {
                            let name = unique_key_name(
                                key_choices
                                    .iter()
                                    .filter(|choice| choice.kind == "independent")
                                    .map(|choice| choice.name.as_str()),
                            );
                            self.pending_key_name = Some((self.selected_provider.clone(), name.clone()));
                            self.pending.push(api.dispatch_live(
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
                            let response = kit::Button::secondary(label).enabled(enabled).show(ui);
                            if response.clicked() && enabled {
                                let raw = raw_relay_account(&api.snapshot, &account.id);
                                self.api_key_create =
                                    Some(ApiKeyCreateDialog::new(&account.id, raw));
                            }
                        }
                    });
                });
                ui.add_space(6.);
                enum KeyListRow<'a> {
                    Header(String),
                    Key(&'a projection::CredentialChoice),
                }
                let mut custom = Vec::new();
                let mut grouped = std::collections::HashMap::<_, Vec<_>>::new();
                let mut has_provided = false;
                for choice in &key_choices {
                    if choice.kind == "independent" {
                        custom.push(KeyListRow::Key(choice));
                    } else if choice.kind == "relay" {
                        has_provided |= !choice.id.starts_with("orphan:");
                        grouped.entry(choice.account_id.as_str()).or_default().push(KeyListRow::Key(choice));
                    }
                }
                let show_headers = !custom.is_empty() && has_provided;
                let mut key_rows = Vec::with_capacity(key_choices.len() + station_accounts.len() + 1);
                if show_headers {
                    key_rows.push(KeyListRow::Header(format!("{} · {}", if en { "Custom keys" } else { "自定义密钥" }, custom.len())));
                }
                key_rows.extend(custom);
                for account in &station_accounts {
                    if let Some(choices) = grouped.remove(account.id.as_str()) {
                        key_rows.push(KeyListRow::Header(projection::account_display_name(account)));
                        key_rows.extend(choices);
                    }
                }
                // Keyboard navigation follows the displayed order, skipping group headings.
                let key_ids: Vec<_> = key_rows.iter().filter_map(|row| match row {
                    KeyListRow::Key(choice) => Some(choice.id.clone()),
                    KeyListRow::Header(_) => None,
                }).collect();
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.;
                    let available = ui.available_width();
                    let detail_width = (available * 0.42).round().clamp(124., 220.);
                    let list_width = available - detail_width - 6.;
                    table_frame(ui, |ui| {
                        ui.set_min_width(list_width - 2.);
                        ui.set_max_width(list_width - 2.);
                        ui.set_min_height(156.);
                        ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                            let width = ui.available_width();
                            kit::table_header(ui, width, [(if en {"Key"} else {"密钥"}, width)]);
                            ui.spacing_mut().item_spacing.y = 0.;
                            crate::scroll::PersistentVertical::new()
                                .id_salt(("provider-key-list", self.selected_provider.as_str()))
                                .max_height(132.)
                                .show_rows(ui, TABLE_ROW_HEIGHT, key_rows.len(), |ui, visible| {
                                    if let Some(id) = self.key_rows.keyboard_single(ui, &key_ids, "provider-key-table") {
                                        self.selected_key = id;
                                    }
                                    self.key_rows.reveal_mapped(ui, visible.start, TABLE_ROW_HEIGHT, |id| {
                                        key_rows.iter().position(|row| matches!(row, KeyListRow::Key(choice) if choice.id == id))
                                    });
                                    for row in &key_rows[visible] {
                                        match row {
                                            KeyListRow::Header(label) => {
                                                kit::group_row(ui, label, TABLE_ROW_HEIGHT);
                                            }
                                            KeyListRow::Key(choice) => {
                                                let indent = show_headers || choice.kind == "relay";
                                                let response = table::key_row(ui, &choice.list_label, choice.id == self.selected_key, indent);
                                                if self.key_rows.row(ui, &response, &choice.id, "provider-key-table") {
                                                    self.selected_key.clone_from(&choice.id);
                                                    self.key_rows.sync(&self.selected_key);
                                                }
                                            }
                                        }
                                    }
                                });
                        });
                    });
                    ui.add_space(6.);
                    ui.vertical(|ui| {
                        ui.set_width(detail_width);
                        ui.spacing_mut().item_spacing.y = 5.;
                        if let Some(choice) = selected_choice.as_ref() {
                            let is_independent = choice.kind == "independent";
                            let is_orphan = choice.id.starts_with("orphan:");
                            let account_auto = station_accounts
                                .iter()
                                .find(|account| account.id == choice.account_id)
                                .is_some_and(|account| account.auto_grouping);
                            ui.allocate_ui_with_layout(Vec2::new(detail_width, 22.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(if en { "Key name" } else { "密钥名" }));
                            });
                            if is_independent || (choice.kind == "relay" && !is_orphan && !account_auto) {
                                let (original, draft) = self
                                    .key_name_drafts
                                    .entry(choice.secret_target.clone())
                                    .or_insert_with(|| (choice.name.clone(), choice.name.clone()));
                                if *original != choice.name {
                                    *original = choice.name.clone();
                                    *draft = choice.name.clone();
                                }
                                let input_id = format!("provider-key-name:{}", choice.secret_target);
                                let response = native_input(ui, draft, detail_width, Some(&input_id), true);
                                if response.lost_focus()
                                    && draft.trim() != choice.name
                                    && !draft.trim().is_empty()
                                {
                                    let next = draft.trim().to_owned();
                                    if is_independent {
                                        self.pending.push(api.dispatch_live(
                                            "provider.key_patch",
                                            json!({
                                                "provider_id": self.selected_provider,
                                                "old_name": choice.name,
                                                "name": next,
                                            }),
                                        ));
                                    } else {
                                        self.pending.push(api.save_relay_key(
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
                                native_input(ui, &mut readonly, detail_width, None, false);
                            }
                            ui.allocate_ui_with_layout(Vec2::new(detail_width, 22.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.label(if en { "Key value" } else { "密钥值" });
                            });
                            let secret = self.key_secrets.entry(choice.secret_target.clone()).or_default();
                            if is_independent && !choice.configured {
                                secret.adopt(String::new());
                            } else {
                                secret.load(
                                    api,
                                    &choice.secret_domain,
                                    "api_key",
                                    &choice.secret_target,
                                );
                            }
                            let ready = secret.loaded() && !secret.busy();
                            let state = provider_key_value_state(secret, is_independent);
                            let revealed = self.revealed_key.as_deref() == Some(&choice.secret_target);
                            let can_copy = !secret.value.is_empty();
                            let mut readonly;
                            let value: &mut dyn egui::TextBuffer = if is_independent {
                                &mut secret.value
                            } else {
                                readonly = secret.value.as_str();
                                &mut readonly
                            };
                            let (response, action) = kit::secret_value_row(
                                ui, ("provider-key-value", &choice.secret_target), value,
                                detail_width, ready, revealed, can_copy, en, state,
                            );
                            match action {
                                Some(kit::KeyAction::ToggleVisibility) => {
                                    self.revealed_key = (!revealed).then(|| choice.secret_target.clone());
                                }
                                Some(kit::KeyAction::Copy) => ui.ctx().copy_text(secret.value.clone()),
                                None => {}
                            }
                            if is_independent
                                && secret.changed()
                                && (response.lost_focus()
                                    || response.has_focus()
                                        && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                            {
                                secret.save_provider_key(api, &choice.secret_target);
                            }
                            if let Some(error) = &secret.error {
                                ui.colored_label(ui.tokens().destructive, error);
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
                            if kit::Button::secondary(cleanup_label).show(ui).clicked()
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
                            if !self.selected_account.is_empty() && kit::tool_button(ui, &lucide::MINUS, if en { "Remove account" } else { "移除账号" }, true)
                                .clicked()
                            {
                                self.confirm_remove_account(api, &station_accounts, en);
                            }
                            if station_accounts.len() < 8
                                && kit::tool_button(ui, &lucide::PLUS, if en { "Add account" } else { "添加账号" }, true).clicked()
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
                                .is_some_and(|(_, account_id, _)| account_id == &account.id);
                            let signing = self.relay.login_account_id() == Some(account.id.as_str());
                            let raw = raw_relay_account(&api.snapshot, &account.id);
                            let status = relay_account_status_label(
                                account,
                                raw,
                                self.relay.login_issue_for(&account.id),
                                checking,
                                signing,
                                en,
                            );
                            let alert = relay_account_has_alert(
                                account,
                                raw,
                                self.relay.login_issue_for(&account.id),
                                checking || signing,
                            );
                            RelayAccountCell {
                                id: account.id.clone(),
                                name: projection::account_display_name(account),
                                status,
                                balance: account
                                    .balance
                                    .map(|value| format!("${value:.2}"))
                                    .unwrap_or_else(|| if en { "None".into() } else { "无".into() }),
                                alert,
                            }
                        })
                        .collect();
                    let table_width = ui.available_width() - 2.;
                    let (account_width, status_width, balance_width) =
                        relay_account_column_widths(&relay_cells, table_width, |label| {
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
                        ui.set_width(table_width);
                        ui.set_min_height(90.);
                        kit::table_header(ui, ui.available_width(), [(if en {"Account"} else {"账号"},account_width), (if en {"Status"} else {"状态"},status_width), (if en {"Balance"} else {"余额"},balance_width)]);
                        if relay_cells.is_empty() {
                            let (empty, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 66.), egui::Sense::hover());
                        ui.painter().text(empty.center(), egui::Align2::CENTER_CENTER, if en { "No accounts connected yet" } else { "还没有连接账号" }, egui::FontId::proportional(12.), ui.tokens().muted_foreground);
                        }
                        ui.spacing_mut().item_spacing.y = 0.;
                        crate::scroll::PersistentVertical::new()
                            .id_salt(("relay-accounts", self.selected_provider.as_str()))
                            .max_height(8. * TABLE_ROW_HEIGHT)
                            .min_scrolled_height(0.)
                            .show_rows(ui, TABLE_ROW_HEIGHT, relay_cells.len(), |ui, visible| {
                                for cell in &relay_cells[visible] {
                                    let selected = cell.id == self.selected_account;
                                    let (rect, response) = kit::table_row(ui, TABLE_ROW_HEIGHT, kit::RowSelection::single(selected), format!("{}, {}, {}", cell.name, cell.status, cell.balance));
                                    let ink = table::ink(ui, selected, false, cell.alert);
                                    let first = rect.left() + account_width;
                                    let second = first + status_width;
                                    table::cell(ui, &response, rect.left()+8.,first,&cell.name,ink);
                                    table::cell(ui, &response, first+8.,second,&cell.status,ink);
                                    table::cell(ui, &response, second+8.,rect.right(),&cell.balance,ink);
                                    if response.clicked() {
                                        self.selected_account.clone_from(&cell.id);
                                    }
                                }
                            });
                        let used_height = TABLE_HEADER_HEIGHT + relay_cells.len() as f32 * TABLE_ROW_HEIGHT;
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
                        ) && !self.relay.login_issue_for(&account.id);
                        let checking = self
                            .relay_restore
                            .as_ref()
                            .is_some_and(|(_, account_id, _)| account_id == &account.id);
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
                            let groups = kit::Button::secondary(groups_label).icon(&lucide::FOLDERS);
                            let mut actions_width = groups.measured_width(ui) + kit::TOOL_SIZE + 4.;
                            if retry_account.is_some() {
                                actions_width += kit::button_width(ui, retry_label) + 4.;
                            }
                            if show_sign_in {
                                actions_width += kit::button_width(ui, sign_in_label) + 4.;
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
                                if groups.enabled(signed && !checking && !signing && self.group.is_none()).show(ui).clicked()
                                {
                                    self.open_group_manager(api, account, en);
                                }
                                if kit::tool_button(ui, &lucide::REFRESH_CW, if en { "Refresh resources" } else { "刷新资源" }, signed && !checking && !signing)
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
                                    && kit::Button::secondary(retry_label).show(ui).clicked()
                                {
                                    self.retry_relay_restore(api, raw);
                                }
                                if show_sign_in
                                    && kit::Button::primary(sign_in_label).show(ui).clicked()
                                {
                                    self.start_account_login(api, account, current_station);
                                }
                            });
                        });
                        if let Some(raw) = raw.as_ref() {
                            let failure = text(&raw["login_failure"]);
                            if !checking && !signing {
                                if let Some(issue) = self.relay.login_issue_message(&account.id) {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(issue)
                                                .size(12.)
                                                .color(ui.tokens().destructive),
                                        )
                                        .wrap(),
                                    );
                                } else if !signed && !failure.is_empty() {
                                    let message = login_failure_message(failure, en);
                                    if !message.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(message)
                                                    .size(12.)
                                                    .color(ui.tokens().muted_foreground),
                                            )
                                            .wrap(),
                                        );
                                    }
                                } else if !signed && raw["password_saved"] != true {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(if en {
                                                "Save a password to use automatic sign-in."
                                            } else {
                                                "未保存密码，无法自动登录。"
                                            })
                                            .size(12.)
                                            .color(ui.tokens().muted_foreground),
                                        )
                                        .wrap(),
                                    );
                                }
                            }
                            if signed && raw["resource_status"] == "unavailable" {
                                let message = if en {
                                    "API resources could not be loaded. Retrying automatically."
                                } else {
                                    "无法加载 API 资源，稍后自动重试。"
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(message)
                                            .size(12.)
                                            .color(ui.tokens().muted_foreground),
                                    )
                                    .wrap(),
                                );
                            }
                            if account.auto_grouping
                                && raw["request_retry_after_seconds"].as_u64().unwrap_or(0) > 0
                            {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(if en {
                                            "The station rate limited the last request. Requests are paused and will resume later."
                                        } else {
                                            "上次请求受到上游限流，已暂停请求，稍后自动继续。"
                                        })
                                        .size(12.)
                                        .color(ui.tokens().muted_foreground),
                                    )
                                    .wrap(),
                                );
                            } else if account.auto_grouping
                                && raw["pending_operation_count"].as_u64().unwrap_or(0) > 0
                            {
                                let count = raw["pending_operation_count"].as_u64().unwrap_or(0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(if en {
                                            format!("Arranging keys in the background, {count} changes remaining. Ready keys remain available.")
                                        } else {
                                            format!("后台正在逐个整理密钥，还剩 {count} 项。可继续使用已就绪的密钥。")
                                        })
                                        .size(12.)
                                        .color(ui.tokens().muted_foreground),
                                    )
                                    .wrap(),
                                );
                            }
                        }
                    }
                    self.relay.show_login_status(ui, api, en);
                }
                ui.add_space(12.);
                    });
            });
            }
        });
        if mobile {
            self.mobile_provider_pane = next_pane;
        }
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
        let mut relogin_clicked = false;
        let selected_expired = cells
            .iter()
            .any(|cell| cell.reference == selected_ref && cell.alert);
        let title = if en { "Account links" } else { "账号关联" };
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 24.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add(egui::Label::new(RichText::new(title).semibold()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.;
                    if !selected_ref.is_empty() {
                        let enabled = kit::busy_action_enabled(
                            selected_logout_pending,
                            api.committing || api.busy || (action_busy && !selected_logout_pending),
                        );
                        let response = kit::busy_tool_button(
                            ui,
                            &lucide::MINUS,
                            if en { "Sign out" } else { "退出登录" },
                            enabled,
                            selected_logout_pending,
                        );
                        if response.clicked() && enabled && !selected_logout_pending {
                            remove_clicked = true;
                        }
                    }
                    if accounts.len() < 8 {
                        let enabled = kit::busy_action_enabled(
                            sibling_pending,
                            api.committing || api.busy || (action_busy && !sibling_pending),
                        );
                        let response = kit::busy_tool_button(
                            ui,
                            &lucide::PLUS,
                            if en { "Add account" } else { "添加账号" },
                            enabled,
                            sibling_pending,
                        );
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
                kit::table_header(
                    ui,
                    table_width,
                    [
                        (if en { "Accounts" } else { "账号" }, account_width),
                        (if en { "Status" } else { "状态" }, status_width),
                    ],
                );
                ui.spacing_mut().item_spacing.y = 0.;
                crate::scroll::PersistentVertical::new()
                    .id_salt(("auth-accounts", self.selected_provider.as_str()))
                    .max_height(8. * TABLE_ROW_HEIGHT)
                    .min_scrolled_height(0.)
                    .show_rows(ui, TABLE_ROW_HEIGHT, cells.len(), |ui, visible| {
                        for cell in &cells[visible] {
                            let selected = cell.reference == self.selected_auth_account;
                            let (rect, response) = kit::table_row(
                                ui,
                                TABLE_ROW_HEIGHT,
                                kit::RowSelection::single(selected),
                                format!("{}, {}", cell.name, cell.status),
                            );
                            let response = response.on_hover_text(&cell.name);
                            let ink = table::ink(ui, selected, false, cell.alert);
                            let split = rect.left() + account_width;
                            table::cell(ui, &response, rect.left() + 8., split, &cell.name, ink);
                            table::cell(ui, &response, split + 8., rect.right(), &cell.status, ink);
                            if response.clicked() {
                                self.selected_auth_account.clone_from(&cell.reference);
                            }
                        }
                    });
            });
        }
        if selected_expired {
            ui.add_space(4.);
            let label = if en { "Sign in again" } else { "重新登录" };
            let enabled = kit::busy_action_enabled(
                selected_relogin_pending,
                api.committing || api.busy || (action_busy && !selected_relogin_pending),
            );
            let response = kit::Button::primary(label)
                .icon(&lucide::LOG_IN)
                .enabled(enabled)
                .busy(selected_relogin_pending)
                .show(ui);
            relogin_clicked = response.clicked() && enabled && !selected_relogin_pending;
        }
        if relogin_clicked {
            let id = api.operation(
                "providers_models",
                "service_provider.auth_start",
                json!({"provider_id": provider_id, "account_ref": selected_ref}),
            );
            self.auth_requests
                .push((id, selected_key, "service_provider.auth_start".to_owned()));
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(1));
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
        if let Some(raw) = raw.as_ref()
            && raw["remember_password"] == true
            && raw["password_saved"] == true
            && self.auto_login_attempted.insert(account.id.clone())
        {
            self.relay.clear_login_issue(&account.id);
            let message = if api.english() {
                "Trying the saved password automatically before opening the sign-in page."
            } else {
                "先尝试使用本机保存的密码自动登录，再打开登录页面。"
            };
            let request = api.host("/host/relay/auto-login", json!({"account_id":account.id}));
            self.relay_restore = Some((request, account.id.clone(), RequestSource::User));
            api.notice(message);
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
        self.relay_restore = Some((request, text(&raw["id"]).to_owned(), RequestSource::User));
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
            self.conceal_keys(api);
            self.group = Some(sheet);
        }
        let id = api.operation(
            "relay_accounts",
            "resources.refresh",
            json!({"account_id": &account.id, "force": true}),
        );
        self.group_refresh = Some((id, account.id.clone()));
    }

    pub(crate) fn provider_toolbar(&mut self, ui: &mut egui::Ui, api: &Api, routes: bool) -> bool {
        let en = api.english();
        let mut active = usize::from(routes);
        let labels = if en {
            ["Providers", "Routes"]
        } else {
            ["供应商", "路由"]
        };
        let has_providers = api.snapshot["domains"]["providers_models"]["providers"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty());
        if crate::mobile::active(ui.ctx()) {
            if routes || has_providers {
                ui.horizontal(|ui| {
                    let tabs_width = (ui.available_width()
                        - crate::mobile::TARGET
                        - ui.spacing().item_spacing.x)
                        .max(0.);
                    ui.allocate_ui_with_layout(
                        Vec2::new(tabs_width, crate::mobile::TARGET),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_max_width(tabs_width);
                            active = mobile_pane_tabs(ui, active, labels, [true; 2]);
                        },
                    );
                    if kit::touch_tool(
                        ui,
                        &lucide::PLUS,
                        if en { "Add wizard" } else { "添加向导" },
                        true,
                    )
                    .clicked()
                    {
                        self.add_provider();
                    }
                });
            } else {
                active = mobile_pane_tabs(ui, active, labels, [true; 2]);
            }
            if has_providers {
                ui.horizontal(|ui| {
                    let width = ui.available_width()
                        - 2. * crate::mobile::TARGET
                        - 2. * ui.spacing().item_spacing.x;
                    self.workspace_filter(ui, active, width, en);
                    self.filter_help(ui, en);
                    self.media_filter_button(ui, active, en);
                });
            }
            ui.add_space(8.);
            return active == 1;
        }
        let stacked = ui.available_width() < if en { 560. } else { 460. };
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 32.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_height(32.);
                ui.spacing_mut().item_spacing.x = crate::kit::PANEL_GAP;
                ui.spacing_mut().interact_size.y = 32.;
                ui.add(shadcn_egui::components::tabs::Tabs::new(
                    &mut active,
                    &labels,
                ));
                if has_providers && !stacked {
                    let width =
                        ui.available_width() - 112. - 2. * kit::TOOL_SIZE - 3. * kit::PANEL_GAP;
                    self.workspace_filter(ui, active, width, en);
                    self.filter_help(ui, en);
                    self.media_filter_button(ui, active, en);
                }
                if active == 1 || has_providers {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if en { "Add wizard" } else { "添加向导" };
                        if kit::Button::primary(label)
                            .icon(&lucide::PLUS)
                            .width(112.)
                            .show(ui)
                            .clicked()
                        {
                            self.add_provider();
                        }
                    });
                }
            },
        );
        if has_providers && stacked {
            ui.horizontal(|ui| {
                let width =
                    ui.available_width() - 2. * kit::TOOL_SIZE - 2. * ui.spacing().item_spacing.x;
                self.workspace_filter(ui, active, width, en);
                self.filter_help(ui, en);
                self.media_filter_button(ui, active, en);
            });
        }
        ui.add_space(8.);
        active == 1
    }

    fn workspace_filter(&mut self, ui: &mut egui::Ui, active: usize, width: f32, en: bool) {
        let (query, hint) = if active == 0 {
            (
                &mut self.model_search,
                if en { "Filter models" } else { "筛选模型" },
            )
        } else {
            (
                &mut self.route_search,
                if en { "Filter routes" } else { "筛选路由" },
            )
        };
        if kit::search_field(
            ui,
            ("workspace-filter", active),
            &mut query.text,
            width,
            hint,
            en,
        )
        .changed()
        {
            query.refresh();
            let media = query.media();
            self.sync_media_filters(ui.ctx(), media);
        }
    }

    fn sync_media_filters(&mut self, ctx: &egui::Context, media: filter::MediaFilter) {
        for query in [&mut self.model_search, &mut self.route_search] {
            if query.media() != media {
                query.set_media(media);
            }
        }
        filter::store_media_filter(ctx, media);
    }

    pub(crate) fn restore_media_filters(&mut self, ctx: &egui::Context) {
        if let Some(media) = filter::load_media_filter(ctx) {
            self.sync_media_filters(ctx, media);
        }
    }

    fn filter_help(&self, ui: &mut egui::Ui, en: bool) {
        let response = workbench_tool(
            ui,
            &lucide::CIRCLE_HELP,
            if en { "Filter syntax" } else { "筛选语法" },
            true,
        );
        let available = ui.ctx().content_rect().size();
        egui::Popup::menu(&response)
            .width((available.x - 24.).clamp(180., 420.))
            .show(|ui| {
                crate::scroll::PersistentVertical::new()
                    .id_salt("filter-help")
                    .max_height((available.y - 70.).clamp(100., 440.))
                    .show(ui, |ui| {
                        ui.label(filter::help(en));
                    });
            });
    }

    fn media_filter_button(&mut self, ui: &mut egui::Ui, active: usize, en: bool) {
        let query = if active == 0 {
            &self.model_search
        } else {
            &self.route_search
        };
        let filtered = query.media() != filter::MediaFilter::default();
        let name = match (en, filtered) {
            (true, false) => "Filter model types",
            (false, false) => "类型筛选",
            (true, true) => "Filter model types (active)",
            (false, true) => "类型筛选（已启用）",
        };
        let response = kit::filter_menu(ui, filtered, name);
        egui::Popup::menu(&response)
            .width(if en { 196. } else { 168. })
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                let query = if active == 0 {
                    &mut self.model_search
                } else {
                    &mut self.route_search
                };
                let mut media = query.media();
                let mut hide_images = !media.include_images;
                native_checkbox(
                    ui,
                    &mut hide_images,
                    if en { "Hide images" } else { "隐藏图片" },
                    true,
                );
                media.include_images = !hide_images;
                let mut hide_audio_video = !media.include_audio_video;
                native_checkbox(
                    ui,
                    &mut hide_audio_video,
                    if en {
                        "Hide audio/video"
                    } else {
                        "隐藏音/视频"
                    },
                    true,
                );
                media.include_audio_video = !hide_audio_video;
                if media != self.model_search.media() {
                    self.sync_media_filters(ui.ctx(), media);
                }
            });
    }

    fn provider_list(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let english = api.english();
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
            let button = kit::Button::primary(label).icon(&lucide::PLUS);
            let button = if crate::mobile::active(ui.ctx()) {
                button.height(crate::mobile::TARGET)
            } else {
                button
            };
            if button.show(ui).clicked() {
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
            let records = providers
                .iter()
                .flat_map(|provider| {
                    provider["models"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|model| {
                            text(&model["model_name"]) == name
                                && self.model_search.media().includes(model)
                        })
                        .map(move |model| (provider, model))
                })
                .collect::<Vec<_>>();
            match self.model_search.matches_group(&records) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    ui.colored_label(ui.tokens().destructive, error);
                    return;
                }
            }
            if records.is_empty() {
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
                        if kit::Button::secondary(if english { "Edit" } else { "编辑" })
                            .show(ui)
                            .clicked()
                        {
                            self.editor = Some(Editor::public(&name));
                        }
                        if kit::Button::destructive(if english { "Delete" } else { "删除" })
                            .show(ui)
                            .clicked()
                        {
                            self.confirm = Some(Confirm::new(
                                if english {
                                    format!("Delete all routes and fallback references for {name}?")
                                } else {
                                    format!("删除公开模型“{name}”的全部线路及回退引用？")
                                },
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

fn empty_provider_copy(english: bool) -> (&'static str, &'static str) {
    if english {
        (
            "Add your first provider",
            "Connect an upstream provider to start routing models through Mothaw.",
        )
    } else {
        (
            "添加第一个供应商",
            "连接一个上游供应商后，即可在模畅中管理和路由模型。",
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
#[test]
fn workspace_toolbar_fits_both_languages_and_focuses_the_active_filter() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let mut providers = Providers::default();
    for language in ["en", "zh-Hans"] {
        api.snapshot =
            json!({"language": language, "domains": {"providers_models": {"providers": [{}]}}})
                .into();
        for width in [296., 366., 400., 480., 780.] {
            for routes in [true, false] {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 200.),
                    )),
                    events: vec![egui::Event::Key {
                        key: egui::Key::F,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::COMMAND,
                    }],
                    ..Default::default()
                };
                let output = ctx.run_ui(input, |ui| {
                    let right = ui.max_rect().right();
                    assert_eq!(providers.provider_toolbar(ui, &api, routes), routes);
                    assert!(
                        ui.min_rect().right() <= right + 1.,
                        "{language} {width} {:?}",
                        ui.min_rect()
                    );
                    assert!(
                        ui.min_rect().height() < 120.,
                        "the toolbar must leave room for the workspace: {language} {width} {:?}",
                        ui.min_rect()
                    );
                    assert!(ui.memory(|m| m.focused().is_some()));
                });
                if width >= 780. {
                    let center = |label: &str| {
                        output
                            .shapes
                            .iter()
                            .find_map(|shape| match &shape.shape {
                                egui::Shape::Text(text) if text.galley.text() == label => {
                                    Some(text.pos.y + text.galley.size().y / 2.)
                                }
                                _ => None,
                            })
                            .unwrap_or_else(|| panic!("missing {label}"))
                    };
                    let filter = match (language, routes) {
                        ("en", true) => "Filter routes",
                        ("en", false) => "Filter models",
                        (_, true) => "筛选路由",
                        (_, false) => "筛选模型",
                    };
                    let tab = if language == "en" {
                        "Providers"
                    } else {
                        "供应商"
                    };
                    let wizard = if language == "en" {
                        "Add wizard"
                    } else {
                        "添加向导"
                    };
                    assert!(
                        (center(tab) - center(filter)).abs() <= 1.,
                        "{language} tab {} filter {}",
                        center(tab),
                        center(filter)
                    );
                    assert!(
                        (center(tab) - center(wizard)).abs() <= 1.,
                        "{language} tab {} wizard {}",
                        center(tab),
                        center(wizard)
                    );
                }
            }
        }
    }
}

// The rate cell keeps eight points on each side, so a multiplier whose digits
// are wider than the fixed column (×0.88 next to ×0.13) is cut to "×0.…".
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn model_rate_column_fits_the_widest_multiplier_text() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    let provider = json!({
        "id": "alpha",
        "display_name": "alpha",
        "enabled": true,
        "models": [
            {"id": "a0000001", "model_name": "qwen4-max", "upstream_model": "qwen4-max", "credit_multiplier": 1.25},
            {"id": "a0000002", "model_name": "gemini-4-neon", "upstream_model": "gemini-4-neon", "credit_multiplier": 0.88},
        ],
    });
    api.snapshot = json!({
        "language": "zh-Hans",
        "revision": 1,
        "domains": {"providers_models": {"providers": [provider.clone()]}},
    })
    .into();
    let mut providers = Providers::default();
    providers.selected_provider = "alpha".into();
    let mut elided = Vec::new();
    for _ in 0..2 {
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1710., 1008.),
                )),
                ..Default::default()
            },
            |ui| providers.provider_workbench(ui, &mut api, std::slice::from_ref(&provider)),
        );
        elided = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "×0.88" => {
                    Some(text.galley.elided)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
    }
    assert_eq!(elided, vec![false], "the rate cell shows ×0.88 in full");
}

#[cfg(test)]
mod empty_provider_tests {
    use super::{empty_provider_copy, empty_provider_wizard_label};

    #[test]
    fn empty_provider_state_uses_the_original_centered_wizard_entry() {
        assert_eq!(empty_provider_copy(false).0, "添加第一个供应商");
        assert_eq!(
            empty_provider_copy(false).1,
            "连接一个上游供应商后，即可在模畅中管理和路由模型。"
        );
        assert_eq!(empty_provider_copy(true).0, "Add your first provider");
        assert_eq!(
            empty_provider_copy(true).1,
            "Connect an upstream provider to start routing models through Mothaw."
        );
        assert_eq!(empty_provider_wizard_label(false), "添加向导…");
        assert_eq!(empty_provider_wizard_label(true), "Add wizard…");
    }
}

#[cfg(test)]
mod control_layout_tests {
    use super::*;

    #[test]
    fn picker_hover_keeps_all_option_positions_and_bounds() {
        use egui::{Event, Pos2, Rect};
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let frame = |events| {
            let mut rows = Vec::new();
            let mut trigger = Rect::NOTHING;
            let output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    rows.clear();
                    trigger = ui
                        .scope(|ui| {
                            native_picker(ui, "picker", "Current", 160., |ui| {
                                for label in ["Default", "备用线路", "Last"] {
                                    let row = ui.selectable_label(label == "Default", label);
                                    rows.push((row.rect, row.hovered()));
                                }
                            });
                        })
                        .response
                        .rect;
                },
            );
            let text = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (trigger, rows, text)
        };
        let pos = frame(vec![]).0.center();
        let mut click = vec![Event::PointerMoved(pos)];
        click.extend([true, false].map(|pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }));
        frame(click);
        frame(vec![]);
        let (_, rows, text) = frame(vec![]);
        assert_eq!(rows.len(), 3);
        assert_eq!(text.len(), 4);
        let bounds = rows.iter().map(|r| r.0).collect::<Vec<_>>();
        for pos in [
            bounds[1].center(),
            bounds[2].center(),
            bounds[0].center(),
            Pos2::ZERO,
        ] {
            let (_, hovered, painted) = frame(vec![Event::PointerMoved(pos)]);
            assert_eq!(painted, text);
            for ((rect, over), expected) in hovered.iter().zip(&bounds) {
                assert_eq!(rect, expected);
                assert_eq!(*over, expected.contains(pos));
            }
        }
    }

    #[test]
    fn long_picker_values_stay_in_their_column_and_match_input_height() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.horizontal(|ui| {
                    let mut value = "Short".to_owned();
                    let input = native_input(ui, &mut value, 168., Some("input-height"), true);
                    let picker = ui
                        .scope(|ui| {
                            native_picker(
                                ui,
                                "long-picker",
                                "river/default/long credential label with a large model group",
                                168.,
                                |_| {},
                            );
                        })
                        .response;
                    assert!(
                        (input.rect.height() - picker.rect.height()).abs() <= 1.,
                        "{:?} {:?}",
                        input.rect,
                        picker.rect
                    );
                    assert!(picker.rect.width() <= 169., "{:?}", picker.rect);
                });
            });
        }
    }

    #[test]
    fn provider_workbench_with_a_long_key_keeps_the_inspector_inside_the_window() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let provider = json!({
            "id":"alpha","display_name":"alpha","enabled":true,
            "key_states":[{"id":"key","name":"river/default/long credential label with a large model group","configured":true}],
            "models":[{"id":"model","model_name":"chat","upstream_model":"chat","enabled":true}]
        });
        for language in ["en", "zh-Hans"] {
            api.snapshot = json!({"language":language,"revision":1,"domains":{"providers_models":{"providers":[provider.clone()]}}}).into();
            for width in [296., 351., 480., 660., 780., 900., 1200.] {
                let mut providers = Providers::default();
                providers.selected_provider = "alpha".into();
                providers.selected_model = "model".into();
                for _ in 0..2 {
                    let _ = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                Vec2::new(width, 800.),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            let right = ui.max_rect().right();
                            providers.provider_workbench(
                                ui,
                                &mut api,
                                std::slice::from_ref(&provider),
                            );
                            assert!(
                                ui.min_rect().right() <= right + 1.,
                                "{language} {width} {:?}",
                                ui.min_rect()
                            );
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn key_picker_sizes_to_its_selected_key() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        ctx.enable_accesskit();
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let picker_width = |api: &mut Api, label: &str| {
            let provider = json!({
                "id":"alpha","display_name":"alpha","enabled":true,
                "key_states":[{"id":"key","name":label,"configured":true}],
                "models":[{"id":"model","model_name":"chat","upstream_model":"chat","enabled":true}]
            });
            api.snapshot = json!({"language":"zh-Hans","revision":1,"domains":{"providers_models":{"providers":[provider.clone()]}}}).into();
            let mut providers = Providers::default();
            providers.selected_provider = "alpha".into();
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1200., 800.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    providers.provider_workbench(ui, api, std::slice::from_ref(&provider));
                },
            );
            let bounds = output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .map(|(_, node)| node)
                .find(|node| node.role() == egui::accesskit::Role::ComboBox)
                .and_then(|node| node.bounds())
                .expect("key picker");
            (bounds.x1 - bounds.x0) as f32
        };
        let short = picker_width(&mut api, "r-grok");
        assert!(
            (64.0..168.0).contains(&short),
            "short key picker should hug its label: {short}"
        );
        let long = picker_width(
            &mut api,
            "river/default/long credential label with a large model group",
        );
        assert!(
            (300.0..450.0).contains(&long),
            "long key picker should fit its label without filling the model column: {long}"
        );
    }

    #[test]
    fn mobile_provider_panes_drill_in_and_preserve_selection_on_return() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        crate::mobile::set_web(&ctx, true);
        ctx.enable_accesskit();
        let provider = json!({
            "id":"alpha", "display_name":"Alpha fixture", "enabled":true,
            "models":[{"id":"model", "model_name":"chat", "upstream_model":"upstream"}]
        });
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"language":"en", "revision":1,
            "domains":{"providers_models":{"providers":[provider.clone()]}}})
        .into();
        let mut page = Providers::default();
        page.selected_provider = "alpha".into();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(320., 590.));
        let mut frame = |page: &mut Providers, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| page.provider_workbench(ui, &mut api, std::slice::from_ref(&provider)),
            )
        };
        let bounds = |output: &egui::FullOutput, label: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .and_then(|(_, node)| node.bounds())
        };
        let tap = |output: &egui::FullOutput, label: &str| {
            let rect = bounds(output, label).expect(label);
            assert!(rect.y1 - rect.y0 >= f64::from(crate::mobile::TARGET) - 1.);
            assert!(rect.x0 >= 0. && rect.x1 <= 321. && rect.y0 >= 0. && rect.y1 <= 590.);
            let pos = egui::pos2(
                ((rect.x0 + rect.x1) / 2.) as f32,
                ((rect.y0 + rect.y1) / 2.) as f32,
            );
            let mut events = vec![egui::Event::PointerMoved(pos)];
            events.extend([true, false].map(|pressed| egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            }));
            events
        };
        let _ = frame(&mut page, vec![]);
        let suppliers = frame(&mut page, vec![]);
        let model_label = "upstream, chat, ";
        assert!(bounds(&suppliers, model_label).is_none());
        let _ = frame(&mut page, tap(&suppliers, "Alpha fixture"));
        assert_eq!(page.mobile_provider_pane, MobileProviderPane::Models);
        let models = frame(&mut page, vec![]);
        assert!(bounds(&models, "Alpha fixture").is_none());
        let _ = frame(&mut page, tap(&models, model_label));
        assert_eq!(page.mobile_provider_pane, MobileProviderPane::Detail);
        assert_eq!(page.selected_model, "model");
        let detail = frame(&mut page, vec![]);
        assert!(bounds(&detail, model_label).is_none());
        let _ = frame(&mut page, tap(&detail, "Models"));
        assert_eq!(page.mobile_provider_pane, MobileProviderPane::Models);
        assert_eq!(page.selected_model, "model");
        let models = frame(&mut page, vec![]);
        assert!(bounds(&models, model_label).is_some());
    }

    #[test]
    fn hiding_a_model_without_a_search_clears_the_inspector_and_action_targets() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        let provider = json!({
            "id":"local", "display_name":"Local", "enabled":true,
            "models":[
                {"id":"img", "model_name":"image", "upstream_model":"image", "serves_images":true},
                {"id":"txt", "model_name":"chat", "upstream_model":"chat"}
            ]
        });
        api.snapshot = json!({"language":"en", "revision":1, "domains":{"providers_models":{"providers":[provider.clone()]}}}).into();
        let mut page = Providers::default();
        page.selected_provider = "local".into();
        page.selected_model = "img".into();
        page.selected_models.insert("img".into());
        for include in [true, false, true] {
            page.sync_media_filters(
                &ctx,
                filter::MediaFilter {
                    include_images: include,
                    ..Default::default()
                },
            );
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                page.provider_workbench(ui, &mut api, std::slice::from_ref(&provider));
            });
            if !include {
                assert!(page.selected_model.is_empty());
                assert!(page.selected_models.is_empty());
                assert!(page.model_rows.selected.is_empty());
            }
        }
        assert!(
            page.selected_model.is_empty(),
            "restoring a filter must not select a row"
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
    fn relay_columns_use_the_width_the_table_actually_has() {
        let rows = [super::RelayAccountCell {
            id: "one".into(),
            name: "long-account-name@example.com".into(),
            status: "Signed in".into(),
            balance: "$123.45".into(),
            alert: false,
        }];
        for width in [96., 180., 302., 640.] {
            let (account, status, balance) =
                super::relay_account_column_widths(&rows, width, |text| text.len() as f32 * 8.);
            assert!((account + status + balance - width).abs() < 0.01);
        }
    }

    #[test]
    fn relay_columns_round_up_fractional_text_widths() {
        for (balance, measured) in [
            ("$76.54", 43.625),
            ("$86.98", 44.28125),
            ("$1066.04", 58.3125),
        ] {
            let rows = [super::RelayAccountCell {
                id: "one".into(),
                name: "riveryang6@gmail.com".into(),
                status: "已登录".into(),
                balance: balance.into(),
                alert: false,
            }];
            let (_, status, balance_width) =
                super::relay_account_column_widths(&rows, 374., |text| match text {
                    "已登录" => 38.6875,
                    _ => measured,
                });
            assert_eq!(status, 56.);
            assert_eq!(balance_width, (measured + 16.).ceil());
            assert!(balance_width - 16. >= measured);
        }
    }

    #[test]
    fn relay_balance_column_uses_free_table_width() {
        let rows = [super::RelayAccountCell {
            id: "one".into(),
            name: "riveryang6@gmail.com".into(),
            status: "已登录".into(),
            balance: "$123456.78".into(),
            alert: false,
        }];
        let (account, status, balance) =
            super::relay_account_column_widths(&rows, 374., |text| match text {
                "已登录" => 38.6875,
                _ => 90.,
            });
        assert!(balance >= 106.);
        assert_eq!(account + status + balance, 374.);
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
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:#?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Signed out"));
        assert!(!texts.iter().any(|text| text == "Start login"));
        assert_eq!(
            texts
                .iter()
                .filter(|text| *text == "user@example.com")
                .count(),
            1
        );
        assert!(!texts.iter().any(|text| text == "Account"));
    }

    #[test]
    fn expired_official_account_offers_relogin_without_duplicate_details() {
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
        for expected in ["账号关联", "账号", "状态", "登录已过期", "重新登录"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:#?}"
            );
        }
        assert_eq!(
            texts
                .iter()
                .filter(|text| *text == "user@example.com")
                .count(),
            1
        );
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("这次登录无法自动续期"))
        );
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
    let pending = &model["pending_relay_resource"];
    if pending.is_object() {
        return provided_rows
            .iter()
            .find(|row| {
                pending["account_id"] == row.account_id.as_str()
                    && pending["resource_id"] == row.resource_id.as_str()
            })
            .and_then(|row| row.multiplier)
            .or_else(|| declared_model_rate(model, integration));
    }
    if let Some(rate) = projection::model_multiplier(model, slots, provided_rows) {
        return Some(rate);
    }
    declared_model_rate(model, integration)
}

fn declared_model_rate(model: &Value, integration: Option<&Value>) -> Option<f64> {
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

const INSPECTOR_ACTION_WIDTH: f32 = 72.;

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

fn native_input(
    ui: &mut egui::Ui,
    value: &mut String,
    width: f32,
    id_salt: Option<&str>,
    enabled: bool,
) -> egui::Response {
    let id = id_salt
        .map(egui::Id::new)
        .unwrap_or_else(|| ui.next_auto_id());
    kit::text_field(ui, id, value, width, enabled, "", false, false)
}

fn native_field_label(ui: &mut egui::Ui, label: &str, width: f32, height: f32) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, label));
    if kit::truncated_line(
        ui,
        rect,
        label,
        egui::FontId::proportional(crate::UI_FONT_SIZE),
        ui.tokens().muted_foreground,
    ) {
        kit::tooltip(ui, &response, label);
    }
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
    let galley = link_galley(
        ui,
        label,
        crate::semibold_font(crate::UI_FONT_SIZE),
        ink,
        rect.width(),
    );
    if galley.elided {
        kit::tooltip(ui, &response, accessible_label);
    }
    if response.has_focus() && !hovered {
        kit::focus_ring(ui, rect.expand(2.), 4.);
    }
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
    let width = ui
        .painter()
        .layout_no_wrap(
            label.to_owned(),
            egui::FontId::proportional(crate::UI_FONT_SIZE),
            ui.tokens().foreground,
        )
        .size()
        .x
        + 24.;
    ui.allocate_ui_with_layout(
        Vec2::new(width, crate::form::INPUT_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_height(crate::form::INPUT_HEIGHT);
            ui.spacing_mut().item_spacing.x = 6.;
            let before = *value;
            let checkbox =
                ui.add(shadcn_egui::components::checkbox::Checkbox::new(value).enabled(enabled));
            let caption = ui.add_enabled(
                enabled,
                egui::Label::new(RichText::new(label).color(ui.tokens().foreground))
                    .sense(egui::Sense::click()),
            );
            if enabled && caption.clicked() {
                *value = !*value;
            }
            let box_rect = checkbox.rect;
            let mut response = checkbox.union(caption);
            if enabled && response.hovered() {
                ui.painter().rect_stroke(
                    box_rect.expand(2.),
                    4.,
                    egui::Stroke::new(1_f32, ui.tokens().ring),
                    egui::StrokeKind::Outside,
                );
            }
            if *value != before {
                response.mark_changed();
                ui.ctx().request_repaint();
            }
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, *value, label)
            });
            if enabled {
                response.on_hover_cursor(egui::CursorIcon::PointingHand)
            } else {
                response
            }
        },
    )
    .inner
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

fn link_galley(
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

fn native_picker<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected: impl Into<egui::WidgetText>,
    width: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    native_picker_sized(ui, id_salt, selected, width, crate::form::INPUT_HEIGHT, add)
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
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_width(width);
            ui.spacing_mut().interact_size.y = height;
            ui.spacing_mut().button_padding = Vec2::new(8., ((height - 18.) * 0.5).max(1.));
            crate::style_picker(ui);
            ui.spacing_mut().combo_width = width;
            egui::ComboBox::from_id_salt(id_salt)
                .popup_style(kit::selection_list_style.into())
                .selected_text(selected)
                .width(width)
                .truncate()
                .icon(native_picker_icon)
                .show_ui(ui, add)
                .inner
        },
    )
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

fn relay_check_status(account: &Value, window: f64) -> Option<&str> {
    let status = text(&account["login_status"]);
    let recent = account["login_observed_seconds_ago"]
        .as_f64()
        .is_some_and(|age| age < window);
    match status {
        // Sending signed_in would import a session. Ask Core to verify its own instead.
        "signed_in" if !recent && account["resource_status"] != "idle" => Some("unknown"),
        "signed_out" if recent && account["password_saved"] != true => None,
        "unknown" | "expired" | "signed_out" => Some(status),
        _ => None,
    }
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

fn relay_account_has_alert(
    account: &projection::RelayAccount,
    raw: Option<&Value>,
    login_issue: bool,
    in_progress: bool,
) -> bool {
    !in_progress
        && (account.login_status == "expired"
            || login_issue
            || raw.is_some_and(|raw| !text(&raw["login_failure"]).is_empty()))
}

fn relay_account_status_label(
    account: &projection::RelayAccount,
    raw: Option<&Value>,
    login_issue: bool,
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
    if login_issue {
        return if english { "Unverified" } else { "未确认" }.into();
    }
    relay_status_label(account, raw, false, false, english)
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
    available: f32,
    measure: impl Fn(&str) -> f32,
) -> (f32, f32, f32) {
    // Text layout returns fractional widths; rounding down leaves the cell
    // a fraction short and egui elides the last glyph.
    let status = rows
        .iter()
        .map(|row| (measure(&row.status) + 16.).ceil())
        .fold(56_f32, f32::max)
        .min(92.);
    let balance = rows
        .iter()
        .map(|row| (measure(&row.balance) + 16.).ceil())
        .fold(56_f32, f32::max);
    // Leave the account identifiable even when the two measured values
    // alone would use the entire table. Full values remain in cell tooltips.
    let reserve = (available / 3.).min(80.);
    let scale = ((available - reserve) / (status + balance)).clamp(0., 1.);
    let status = (status * scale).floor();
    let balance = (balance * scale).floor();
    (available - status - balance, status, balance)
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

fn provider_key_value_state(secret: &SecretField, editable: bool) -> kit::SecretValueState {
    use kit::SecretValueState;
    if secret.busy() && !secret.loaded() {
        SecretValueState::Loading
    } else if secret.error.is_some() || !secret.loaded() {
        SecretValueState::Unavailable
    } else if !editable && secret.value.is_empty() {
        SecretValueState::Empty
    } else {
        SecretValueState::Ready
    }
}

fn model_selection_signature(model: &Value) -> String {
    format!(
        "{}\x1f{}\x1f{}",
        text(&model["id"]),
        text(&model["provider_key_id"]),
        text(&model["api_key_name"])
    )
}

fn model_key_choice<'a>(
    model: &Value,
    choices: &'a [projection::CredentialChoice],
) -> Option<&'a projection::CredentialChoice> {
    let slot_id = text(&model["provider_key_id"]).trim();
    if !slot_id.is_empty()
        && let Some(choice) = choices.iter().find(|choice| choice.slot_id == slot_id)
    {
        return Some(choice);
    }
    let name = text(&model["api_key_name"]).trim();
    if name.is_empty() {
        return None;
    }
    let mut matches = choices.iter().filter(|choice| choice.name == name);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

#[cfg(test)]
mod relay_key_panel_tests {
    use super::*;

    #[test]
    fn saved_password_login_stays_in_checking_state_until_the_reply_arrives() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://ui-fixture.invalid".into(), None, None);
        api.snapshot = json!({
            "domains": {
                "relay_accounts": {"accounts": [{
                    "id": "account-a",
                    "type": "newapi",
                    "origin": "https://relay.example",
                    "login_status": "expired",
                    "login_failure": "rejected",
                    "remember_password": true,
                    "password_saved": true
                }]}
            }
        })
        .into();
        let account = projection::RelayAccount {
            id: "account-a".into(),
            kind: "newapi".into(),
            origin: "https://relay.example".into(),
            login_status: "expired".into(),
            ..Default::default()
        };
        let station = projection::RelayStation {
            id: "station-a".into(),
            kind: "newapi".into(),
            origin: "https://relay.example".into(),
            ..Default::default()
        };
        let mut providers = Providers::default();

        providers.start_account_login(&mut api, &account, &station);

        let (request, account_id, _) = providers
            .relay_restore
            .as_ref()
            .expect("saved-password login should be tracked")
            .to_owned();
        assert_eq!(account_id, "account-a");
        let recorded = api
            .recorded_test_request(request)
            .expect("auto-login request should be recorded");
        assert_eq!(recorded.0, "/host/relay/auto-login");
        assert_eq!(recorded.1, &json!({"account_id":"account-a"}));
        assert!(!providers.relay.login_issue_for("account-a"));
        assert_eq!(providers.relay.error(), None);
        assert_eq!(
            relay_account_status_label(&account, None, true, true, false, true),
            "Checking"
        );
        assert_eq!(
            relay_account_status_label(&account, None, true, false, true, true),
            "Signing in"
        );
        assert_eq!(
            relay_account_status_label(&account, None, true, false, false, true),
            "Unverified"
        );
        assert!(!relay_account_has_alert(
            &account,
            Some(&api.snapshot["domains"]["relay_accounts"]["accounts"][0]),
            false,
            true,
        ));

        providers.poll_relay_actions(&mut api, true, "providers");
        assert!(
            providers.relay_restore.is_some(),
            "an unresolved reply stays in checking"
        );

        api.insert_test_reply(request, Ok(json!({"restored":true})));
        providers.poll_relay_actions(&mut api, true, "providers");
        assert!(providers.relay_restore.is_none());
        assert!(!providers.relay.login_issue_for("account-a"));
        assert!(matches!(&api.message, Some((false, text)) if text.contains("restored")));

        providers.auto_login_attempted.remove("account-a");
        providers.start_account_login(&mut api, &account, &station);
        let failure_request = providers.relay_restore.as_ref().unwrap().0;
        api.insert_test_reply(failure_request, Err("saved password rejected".into()));
        providers.poll_relay_actions(&mut api, true, "providers");
        assert!(providers.relay_restore.is_none());
        assert!(providers.relay.login_issue_for("account-a"));
        assert_eq!(api.message, Some((true, "saved password rejected".into())));
    }

    #[test]
    fn background_relay_checks_preserve_user_feedback_even_after_navigation() {
        for password in [true, false] {
            for success in [false, true] {
                let mut api = Api::new(
                    egui::Context::default(),
                    "http://ui-fixture.invalid".into(),
                    Some("native".into()),
                    None,
                );
                api.snapshot = json!({
                    "domains": {
                        "providers_models":{"providers":[{"id":"p","relay_station_id":"s"}]},
                        "relay_accounts":{"accounts":[{
                            "id":"a","station_id":"s","type":"sub2api","label":"Station",
                            "origin":"https://example.test","login_status":"signed_in",
                            "login_observed_seconds_ago":120,"resource_status":"ready",
                            "remember_password":password,"password_saved":password
                        }]}
                    }
                })
                .into();
                let mut providers = Providers::default();
                providers.selected_provider = "p".into();
                providers.auto_probe_relay_accounts(&mut api);
                let id = providers.relay_restore.as_ref().unwrap().0;
                api.notice("Saved.");
                api.insert_test_reply(
                    id,
                    if success {
                        Ok(json!({"login_status":"signed_in"}))
                    } else {
                        Err("check failed".into())
                    },
                );
                providers.poll_relay_actions(&mut api, true, "settings");
                assert_eq!(api.message, Some((false, "Saved.".into())));
                assert_eq!(providers.relay.login_issue_for("a"), !success);
                assert!(providers.relay_restore.is_none());
            }
        }
    }

    #[test]
    fn background_resource_failure_only_schedules_a_retry() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://ui-fixture.invalid".into(),
            None,
            None,
        );
        let mut providers = Providers::default();
        providers.relay_resource_requests.push((42, "a".into()));
        api.insert_test_reply(42, Err("unavailable".into()));
        providers.poll_relay_actions(&mut api, true, "providers");
        assert!(api.message.is_none());
        assert!(providers.relay_resource_retry_at.contains_key("a"));
    }

    #[test]
    fn provider_key_value_state_covers_loading_empty_ready_and_unavailable() {
        use kit::SecretValueState;

        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://ui-fixture.invalid".into(), None, None);
        let mut loading = SecretField::default();
        loading.load(&mut api, "providers_models", "api_key", "target");
        assert_eq!(
            provider_key_value_state(&loading, false),
            SecretValueState::Loading
        );

        let mut empty = SecretField::default();
        empty.replace_clean(String::new());
        assert_eq!(
            provider_key_value_state(&empty, false),
            SecretValueState::Empty
        );
        assert_eq!(
            provider_key_value_state(&empty, true),
            SecretValueState::Ready
        );

        let mut ready = SecretField::default();
        ready.replace_clean("configured-secret".into());
        assert_eq!(
            provider_key_value_state(&ready, false),
            SecretValueState::Ready
        );

        let mut failed = SecretField::default();
        failed.error = Some("synthetic read failure".into());
        assert_eq!(
            provider_key_value_state(&failed, false),
            SecretValueState::Unavailable
        );
    }

    #[test]
    fn relay_model_rate_is_independent_of_route_order() {
        let provider = json!({"key_states":[{
            "id":"slot", "name":"gpt-plus",
            "source":{"kind":"relay", "account_id":"account", "resource_id":"key"}
        }]});
        let snapshot = json!({"domains":{"relay_accounts":{"accounts":[{
            "id":"account",
            "groups":[{"id":"plus", "name":"gpt-plus", "multiplier":0.02}],
            "resources":[{"id":"key", "name":"gpt-plus", "group_id":"plus"}]
        }]}}});
        let accounts = projection::relay_accounts(&snapshot);
        let slots = projection::key_slots(&provider);
        let rows = projection::provided_rows(&provider, &accounts, false);
        let mut model = json!({"provider_key_id":"slot", "order_mode":"manual", "order":1000});
        assert_eq!(model_rate(&model, &slots, &rows, None), Some(0.02));
        assert_eq!(model_rate(&model, &slots, &[], None), None);
        model["order_mode"] = json!("relay_multiplier");
        assert_eq!(model_rate(&model, &slots, &rows, None), Some(0.02));
    }

    #[test]
    fn missing_multiplier_is_never_inferred_from_sort_order() {
        for order in [0, 7] {
            let model = json!({"order_mode":"relay_multiplier", "order":order,
                "effective_order":order,"upstream_model":"speech"});
            assert_eq!(model_rate(&model, &[], &[], None), None);
            let catalog = json!({"models":[{"id":"speech","rate":0.25}]});
            assert_eq!(model_rate(&model, &[], &[], Some(&catalog)), Some(0.25));
        }
        assert_eq!(
            model_rate(&json!({"billing":{"free":true}}), &[], &[], None),
            Some(0.)
        );
    }

    #[test]
    fn relay_model_rate_does_not_let_a_zero_order_hide_a_declared_rate() {
        let model = json!({
            "order_mode":"relay_multiplier",
            "order":0,
            "effective_order":0,
            "credit_multiplier":0.05
        });
        assert_eq!(model_rate(&model, &[], &[], None), Some(0.05));
    }

    #[test]
    fn selecting_a_model_syncs_the_key_picker_to_its_bound_slot() {
        let choices = vec![
            projection::CredentialChoice {
                id: "custom:slot-text".into(),
                slot_id: "slot-text".into(),
                name: "text-models".into(),
                ..Default::default()
            },
            projection::CredentialChoice {
                id: "custom:slot-image".into(),
                slot_id: "slot-image".into(),
                name: "image-models".into(),
                ..Default::default()
            },
        ];
        let image =
            json!({"id":"image-1","provider_key_id":"slot-image","api_key_name":"image-models"});
        assert_eq!(
            model_key_choice(&image, &choices).unwrap().id,
            "custom:slot-image"
        );
        let name_only = json!({"id":"image-1","api_key_name":"image-models"});
        assert_eq!(
            model_key_choice(&name_only, &choices).unwrap().id,
            "custom:slot-image"
        );
    }

    #[test]
    fn relay_check_window_reuses_only_settled_observations() {
        let mut account = json!({"login_status":"signed_in", "resource_status":"ready", "login_observed_seconds_ago":5.0});
        assert_eq!(relay_check_status(&account, 60.), None);
        assert_eq!(relay_check_status(&account, 5.), Some("unknown"));
        assert_eq!(relay_check_status(&account, 0.), Some("unknown"));
        account["resource_status"] = "idle".into();
        assert_eq!(relay_check_status(&account, 0.), None);
        account["login_status"] = "signed_out".into();
        assert_eq!(relay_check_status(&account, 60.), None);
        account["password_saved"] = true.into();
        assert_eq!(relay_check_status(&account, 60.), Some("signed_out"));
        account["login_status"] = "expired".into();
        assert_eq!(relay_check_status(&account, 60.), Some("expired"));
    }

    #[test]
    fn relay_startup_only_restores_native_sessions_and_keeps_web_resource_refresh() {
        for native in [false, true] {
            for resource_status in ["ready", "idle"] {
                let ctx = egui::Context::default();
                let mut api = Api::new(
                    ctx,
                    "http://127.0.0.1:9".into(),
                    native.then(|| "test-native-session".into()),
                    None,
                );
                api.snapshot = json!({
                    "revision":1,
                    "domains":{
                        "providers_models":{"providers":[{
                            "id":"provider-a","relay_station_id":"station-a"
                        }]},
                        "relay_accounts":{"accounts":[{
                            "id":"account-a","type":"newapi","label":"Test station",
                            "station_id":"station-a","origin":"https://example.test",
                            "login_status":"signed_in","login_observed_seconds_ago":120,
                            "resource_status":resource_status
                        }]}
                    }
                })
                .into();
                let mut providers = Providers::default();
                providers.selected_provider = "provider-a".into();
                providers.auto_probe_relay_accounts(&mut api);
                assert_eq!(
                    providers.relay_restore.is_some(),
                    native && resource_status == "ready",
                    "native={native}, resources={resource_status}"
                );
                assert_eq!(
                    providers.relay_resource_requests.len(),
                    usize::from(resource_status == "idle"),
                    "native={native}, resources={resource_status}"
                );
            }
        }
    }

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
mod button_tests {
    use super::*;
    use eframe::egui::{self, Event, PointerButton, Pos2, RawInput, Rect, vec2};

    #[test]
    fn toolbar_glyphs_share_the_same_size_even_while_disabled_or_busy() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let _ = ctx.run_ui(Default::default(), |ui| {
            let add = kit::tool_button(ui, &lucide::PLUS, "Add model", true);
            let remove = kit::tool_button(ui, &lucide::MINUS, "Remove model", false);
            let busy = kit::busy_tool_button(ui, &lucide::REFRESH_CW, "Refresh", true, true);
            assert_eq!(add.rect.size(), remove.rect.size());
            assert_eq!(add.rect.size(), busy.rect.size());
            assert_eq!(add.rect.size(), Vec2::splat(24.));
        });
    }

    #[test]
    fn own_busy_action_stays_enabled_while_another_action_disables_it() {
        assert!(kit::busy_action_enabled(true, false));
        assert!(kit::busy_action_enabled(true, true));
        assert!(kit::busy_action_enabled(false, false));
        assert!(!kit::busy_action_enabled(false, true));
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
                    let _ = kit::busy_tool_button(ui, &lucide::REFRESH_CW, "Refresh", true, true);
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
                            let response = kit::Button::primary("Save")
                                .width(100.)
                                .enabled(enabled)
                                .busy(true)
                                .show(ui);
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
mod secret_selection_tests {
    use super::*;

    #[test]
    fn switching_selected_secret_discards_unselected_read_values_and_reveals() {
        let ctx = egui::Context::default();
        let mut api = Api::new(ctx, "http://ui-fixture.invalid".into(), None, None);
        let mut providers = Providers::default();
        let mut first = SecretField::default();
        first.adopt("synthetic-secret-one".into());
        let mut second = SecretField::default();
        second.adopt("synthetic-secret-two".into());
        providers.key_secrets.insert("first".into(), first);
        providers.key_secrets.insert("second".into(), second);
        providers.revealed_key = Some("first".into());

        providers.sync_selected_key_secret(&mut api, Some("second"));

        assert!(!providers.key_secrets.contains_key("first"));
        assert_eq!(
            providers.key_secrets["second"].value,
            "synthetic-secret-two"
        );
        assert!(providers.revealed_key.is_none());
    }

    #[test]
    fn switching_keys_conceals_but_keeps_an_unsaved_edit() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        let mut providers = Providers::default();
        let field = providers.key_secrets.entry("one".into()).or_default();
        field.adopt("baseline".into());
        field.value = "draft".into();
        providers.revealed_key = Some("one".into());
        providers.sync_selected_key_secret(&mut api, Some("two"));
        assert!(providers.revealed_key.is_none());
        assert_eq!(providers.key_secrets["one"].value, "draft");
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
