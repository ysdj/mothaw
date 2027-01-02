use std::collections::BTreeSet;
use web_time::{SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Stroke, Vec2};

use super::auth_challenge::{AuthChallengeRequest, request_from_summary};
use super::forms::Confirm;
use super::viewport::ChildViewport;
use super::{Api, Value, json};
use crate::kit::{self, Button};
use crate::relay::Relay;
use crate::settings::native_text_field;
use crate::theme::ThemeTokens;
use shadcn_egui::icons::lucide;

const WINDOW_WIDTH: f32 = 620.;
const FORM_WIDTH: f32 = 520.;
const CONTENT_TOP: f32 = 18.;
const FORM_TOP: f32 = 52.;
const ROW_PITCH: f32 = 55.;
const FOOTER_HEIGHT: f32 = 46.;

const WIZARD_PENDING_KEY_PREFIX: &str = "__wizard_provider__";

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Service {
    #[default]
    None,
    WorkBuddy,
    WorkBuddyGlobal,
    OurFreeModel,
    OurFreeModelKilo,
    /// The wizard already wrote the provider, key, and selected models.
    Completed,
}

impl Service {
    pub(super) fn operation(self) -> Option<&'static str> {
        match self {
            Self::WorkBuddy => Some("workbuddy"),
            Self::WorkBuddyGlobal => Some("workbuddy-global"),
            Self::OurFreeModel => Some("our-free-model"),
            Self::OurFreeModelKilo => Some("our-free-model-kilo"),
            Self::None | Self::Completed => None,
        }
    }

    pub(super) fn provider_kind(self) -> Option<&'static str> {
        match self {
            Self::WorkBuddy => Some("workbuddy_login"),
            Self::WorkBuddyGlobal => Some("workbuddy_global_login"),
            Self::OurFreeModel => Some("our_free_model_login"),
            Self::OurFreeModelKilo => Some("our_free_model_login"),
            Self::None | Self::Completed => None,
        }
    }

    pub(super) fn model_operation(self) -> Option<&'static str> {
        match self {
            Self::WorkBuddy | Self::WorkBuddyGlobal => Some("workbuddy_models"),
            Self::OurFreeModel | Self::OurFreeModelKilo => Some("our_free_model_models"),
            Self::None | Self::Completed => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Api,
    OpenAi,
    WorkBuddy,
    WorkBuddyGlobal,
    OurFreeModel,
    OurFreeModelKilo,
}

impl Kind {
    const ALL: [Self; 6] = [
        Self::Api,
        Self::OpenAi,
        Self::WorkBuddy,
        Self::WorkBuddyGlobal,
        Self::OurFreeModel,
        Self::OurFreeModelKilo,
    ];

    fn service(self) -> Service {
        match self {
            Self::Api | Self::OpenAi => Service::None,
            Self::WorkBuddy => Service::WorkBuddy,
            Self::WorkBuddyGlobal => Service::WorkBuddyGlobal,
            Self::OurFreeModel => Service::OurFreeModel,
            Self::OurFreeModelKilo => Service::OurFreeModelKilo,
        }
    }

    fn service_kind(self) -> Option<&'static str> {
        match self {
            Self::Api => None,
            Self::OpenAi => Some("openai_login"),
            other => other.service().provider_kind(),
        }
    }

    fn label(self, en: bool) -> &'static str {
        match (self, en) {
            (Self::Api, false) => "API 供应商",
            (Self::Api, true) => "API vendor",
            (Self::OpenAi, _) => "OpenAI",
            (Self::WorkBuddy, _) => "WorkBuddy",
            (Self::WorkBuddyGlobal, _) => "WorkBuddy Global",
            (Self::OurFreeModel, false) => "Our Free Model · OpenCode 通道",
            (Self::OurFreeModel, true) => "Our Free Model · OpenCode channel",
            (Self::OurFreeModelKilo, false) => "Our Free Model · Kilo 通道",
            (Self::OurFreeModelKilo, true) => "Our Free Model · Kilo channel",
        }
    }

    fn default_name(self) -> &'static str {
        match self {
            Self::Api => "",
            Self::OpenAi => "OpenAI",
            Self::WorkBuddy => "WorkBuddy",
            Self::WorkBuddyGlobal => "WorkBuddy Global",
            Self::OurFreeModel => "Our Free Model · OpenCode",
            Self::OurFreeModelKilo => "Our Free Model · Kilo",
        }
    }

    fn fixed_base_url(self) -> Option<&'static str> {
        match self {
            Self::Api => None,
            Self::OpenAi => Some("https://api.openai.com/v1"),
            Self::WorkBuddy => Some("https://copilot.tencent.com"),
            Self::WorkBuddyGlobal => Some("https://www.workbuddy.ai"),
            Self::OurFreeModel | Self::OurFreeModelKilo => Some(""),
        }
    }

    fn edits_base_url(self) -> bool {
        matches!(self, Self::Api | Self::OpenAi)
    }

    fn shows_base_url(self) -> bool {
        matches!(self, Self::Api | Self::OpenAi)
    }

    fn needs_key_step(self) -> bool {
        matches!(self, Self::Api | Self::OpenAi)
    }

    fn auth_path_selectable(self) -> bool {
        matches!(self, Self::OpenAi)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Provider,
    Keys,
    Model,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    New,
    Existing,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyPath {
    Manual,
    Login,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum FetchState {
    #[default]
    Idle,
    Loading,
    Ready,
    Empty,
    Unavailable,
}

#[derive(Clone)]
struct ModelChoice {
    id: String,
    label: String,
    capabilities: Value,
}

#[derive(Clone)]
struct ManualModel {
    id: u64,
    name: String,
    upstream: String,
}

#[derive(Clone, Debug)]
enum Job {
    CreateKey { key_name: String },
    Capability { key_name: String },
    StageSecret { key_name: String },
    FetchModels,
    CreateProviderForFinish { add_models: bool },
    CreateServiceProviderForFinish { add_models: bool },
    AddModels,
    DetectRelayType,
    RefreshRelayResources,
    CreateRelayProvider { add_models: bool, import_key: bool },
    BindRelayStation { add_models: bool, import_key: bool },
    ImportRelayKey { add_models: bool },
    SelectRelayModels { model_ids: Vec<String>, next: usize },
    CreateOfficialProvider,
    OfficialAuthStart,
    OfficialAuthStatus,
    OfficialAuthCancel,
    OfficialAuthLogout,
}

#[derive(Clone, Debug)]
enum WorkBuddyJob {
    Status { refresh_models_on_signed_in: bool },
    Login,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobBusyKind {
    Processing,
    Login,
    Resources,
    Background,
}

impl Job {
    fn busy_kind(&self) -> JobBusyKind {
        match self {
            Self::CreateKey { .. }
            | Self::Capability { .. }
            | Self::StageSecret { .. }
            | Self::CreateProviderForFinish { .. }
            | Self::CreateServiceProviderForFinish { .. }
            | Self::AddModels
            | Self::CreateRelayProvider { .. }
            | Self::BindRelayStation { .. }
            | Self::ImportRelayKey { .. }
            | Self::SelectRelayModels { .. }
            | Self::CreateOfficialProvider => JobBusyKind::Processing,
            Self::DetectRelayType => JobBusyKind::Login,
            Self::RefreshRelayResources => JobBusyKind::Resources,
            Self::FetchModels
            | Self::OfficialAuthStart
            | Self::OfficialAuthStatus
            | Self::OfficialAuthCancel
            | Self::OfficialAuthLogout => JobBusyKind::Background,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WizardBusyState {
    global_busy: bool,
    processing: bool,
    login_busy: bool,
    sign_in_active: bool,
    resources_busy: bool,
    workbuddy_busy: bool,
}

impl WizardBusyState {
    fn from_parts(
        job: Option<&Job>,
        discard_pending: bool,
        relay_login_in_flight: bool,
        api_busy: bool,
    ) -> Self {
        let kind = job.map(Job::busy_kind);
        Self {
            global_busy: discard_pending || api_busy,
            processing: kind == Some(JobBusyKind::Processing),
            login_busy: relay_login_in_flight || kind == Some(JobBusyKind::Login),
            sign_in_active: relay_login_in_flight,
            resources_busy: kind == Some(JobBusyKind::Resources),
            workbuddy_busy: false,
        }
    }

    fn from_wizard(wizard: &Wizard, api: &Api) -> Self {
        let mut state = Self::from_parts(
            wizard.pending.as_ref().map(|(_, job)| job),
            !wizard.discard_requests.is_empty(),
            wizard.relay.sign_in_active(),
            api.committing || api.busy || api.initial_loading(),
        );
        state.workbuddy_busy = wizard.workbuddy_pending.is_some();
        state
    }

    #[cfg(test)]
    fn with_workbuddy_busy(mut self, workbuddy_busy: bool) -> Self {
        self.workbuddy_busy = workbuddy_busy;
        self
    }

    fn is_global_busy(self) -> bool {
        self.global_busy
    }

    fn is_processing(self) -> bool {
        self.processing
    }

    fn is_login_busy(self) -> bool {
        self.login_busy
    }

    fn is_sign_in_active(self) -> bool {
        self.sign_in_active
    }

    fn is_resources_busy(self) -> bool {
        self.resources_busy
    }

    fn is_workbuddy_busy(self) -> bool {
        self.workbuddy_busy
    }

    fn is_wizard_busy(self) -> bool {
        self.is_global_busy() || self.processing || self.login_busy || self.resources_busy
    }

    fn close_enabled(self) -> bool {
        !self.processing
    }

    fn back_enabled(self) -> bool {
        !(self.is_global_busy() || self.processing)
    }

    fn finish_enabled(self) -> bool {
        self.processing || !self.is_wizard_busy()
    }

    fn primary_enabled(self, model_needs_pick: bool) -> bool {
        self.finish_enabled() && !model_needs_pick
    }

    fn relay_action_enabled(self, own_busy: bool, endpoint_ready: bool) -> bool {
        (own_busy || !self.is_wizard_busy()) && endpoint_ready
    }

    fn workbuddy_action_enabled(self) -> bool {
        self.workbuddy_busy || !self.is_wizard_busy()
    }

    fn can_start_action(self) -> bool {
        !self.is_wizard_busy()
    }

    fn can_start_back(self) -> bool {
        self.back_enabled()
    }
}

pub(super) struct Outcome {
    pub(super) provider: String,
    pub(super) service: Service,
}

pub(super) struct Wizard {
    open: bool,
    step: Step,
    kind: Kind,
    mode: Mode,
    provider_selection: String,
    name: String,
    name_suggestion: String,
    endpoint: String,
    key_path: KeyPath,
    key_selection: String,
    key_name: String,
    key_value: String,
    relay: Relay,
    relay_account_id: String,
    relay_resource_id: String,
    key_ready: bool,
    provider_id: String,
    pending_key_token: String,
    pending_key_name: String,
    staged_pending_key: bool,
    discard_requests: Vec<u64>,
    ignored_requests: Vec<u64>,
    effective_key_name: String,
    models: Vec<ModelChoice>,
    selected_models: BTreeSet<String>,
    manual_models: Vec<ManualModel>,
    selected_manual: BTreeSet<u64>,
    next_manual_id: u64,
    model_name: String,
    upstream_model: String,
    fetch_state: FetchState,
    fetch_detail: String,
    pending: Option<(u64, Job)>,
    completed: Option<(String, Service)>,
    error: Option<String>,
    last_height: f32,
    auto_saved_account: String,
    official_account_ref: String,
    official_status: String,
    official_verification_uri: String,
    official_user_code: String,
    official_poll_next: Option<web_time::Instant>,
    logout_confirm: Option<Confirm>,
    auto_refreshed_relay_accounts: BTreeSet<String>,
    auth_challenge_requests: Vec<AuthChallengeRequest>,
    login_failure: Option<String>,
    workbuddy_account: Option<Value>,
    workbuddy_pending: Option<(u64, WorkBuddyJob)>,
}

impl Default for Wizard {
    fn default() -> Self {
        let (pending_key_token, pending_key_name) = new_pending_key_identity();
        Self {
            open: false,
            step: Step::Provider,
            kind: Kind::Api,
            mode: Mode::New,
            provider_selection: String::new(),
            name: String::new(),
            name_suggestion: String::new(),
            endpoint: String::new(),
            key_path: KeyPath::Manual,
            key_selection: String::new(),
            key_name: String::new(),
            key_value: String::new(),
            relay: Relay::default(),
            relay_account_id: String::new(),
            relay_resource_id: String::new(),
            key_ready: false,
            provider_id: String::new(),
            pending_key_token,
            pending_key_name,
            staged_pending_key: false,
            discard_requests: Vec::new(),
            ignored_requests: Vec::new(),
            effective_key_name: String::new(),
            models: Vec::new(),
            selected_models: BTreeSet::new(),
            manual_models: Vec::new(),
            selected_manual: BTreeSet::new(),
            next_manual_id: 1,
            model_name: String::new(),
            upstream_model: String::new(),
            fetch_state: FetchState::Idle,
            fetch_detail: String::new(),
            pending: None,
            completed: None,
            error: None,
            last_height: 460.,
            auto_saved_account: String::new(),
            official_account_ref: String::new(),
            official_status: String::new(),
            official_verification_uri: String::new(),
            official_user_code: String::new(),
            official_poll_next: None,
            logout_confirm: None,
            auto_refreshed_relay_accounts: BTreeSet::new(),
            auth_challenge_requests: Vec::new(),
            login_failure: None,
            workbuddy_account: None,
            workbuddy_pending: None,
        }
    }
}

impl Wizard {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn open(&mut self) {
        let ignored = std::mem::take(&mut self.ignored_requests);
        let discard = std::mem::take(&mut self.discard_requests);
        *self = Self {
            open: true,
            ignored_requests: ignored,
            discard_requests: discard,
            ..Self::default()
        };
    }

    pub(super) fn take_auth_challenge_requests(&mut self) -> Vec<AuthChallengeRequest> {
        std::mem::take(&mut self.auth_challenge_requests)
    }

    fn reset_for_kind(&mut self, kind: Kind, api: &Api) {
        self.kind = kind;
        self.mode = Mode::New;
        self.provider_selection.clear();
        self.key_path = if kind == Kind::Api {
            KeyPath::Manual
        } else {
            KeyPath::Login
        };
        self.endpoint = kind.fixed_base_url().unwrap_or_default().to_owned();
        self.name = if kind.default_name().is_empty() {
            String::new()
        } else {
            unique_service_name(api, kind.default_name())
        };
        self.name_suggestion = self.name.clone();
        self.key_selection.clear();
        self.key_name = suggest_key_name(api);
        self.key_value.clear();
        self.relay_account_id.clear();
        self.relay_resource_id.clear();
        self.key_ready = false;
        self.provider_id.clear();
        self.staged_pending_key = false;
        self.effective_key_name.clear();
        self.models.clear();
        self.selected_models.clear();
        self.manual_models.clear();
        self.selected_manual.clear();
        self.model_name.clear();
        self.upstream_model.clear();
        self.fetch_state = FetchState::Idle;
        self.fetch_detail.clear();
        self.error = None;
        self.auto_saved_account.clear();
        self.official_account_ref.clear();
        self.official_status.clear();
        self.official_verification_uri.clear();
        self.official_user_code.clear();
        self.official_poll_next = None;
        self.auth_challenge_requests.clear();
        self.login_failure = None;
        self.retire_workbuddy_pending();
        self.workbuddy_account = None;
    }

    fn is_official(&self) -> bool {
        self.kind == Kind::OpenAi
    }

    fn is_official_login(&self) -> bool {
        self.is_official() && self.key_path == KeyPath::Login
    }

    fn is_service_catalog(&self) -> bool {
        matches!(
            self.kind,
            Kind::WorkBuddy | Kind::WorkBuddyGlobal | Kind::OurFreeModel | Kind::OurFreeModelKilo
        )
    }

    fn is_workbuddy(&self) -> bool {
        matches!(self.kind, Kind::WorkBuddy | Kind::WorkBuddyGlobal)
    }

    fn workbuddy_provider_key(&self) -> Option<&'static str> {
        match self.kind {
            Kind::WorkBuddy => Some("workbuddy"),
            Kind::WorkBuddyGlobal => Some("workbuddy-global"),
            _ => None,
        }
    }

    fn workbuddy_signed_in(&self) -> bool {
        self.workbuddy_account
            .as_ref()
            .is_some_and(|account| account["state"] == "signed-in")
    }

    fn generic_model_step(&self) -> bool {
        !self.is_service_catalog() && !(self.is_official() && self.key_path == KeyPath::Login)
    }

    fn finishing_provider(&self) -> bool {
        self.mode == Mode::New
            || (!self.provider_selection.is_empty() && self.provider_id == self.provider_selection)
    }

    fn station_self_grouped(&self, api: &Api) -> bool {
        station_self_grouped_settings(
            self.key_path,
            self.is_official(),
            self.relay_account(api).as_ref(),
        )
    }

    fn key_step_skipped(&self, api: &Api) -> bool {
        self.kind.needs_key_step() && self.station_self_grouped(api)
    }

    fn window_height(&self, skipped: bool) -> f32 {
        match self.step {
            Step::Keys if skipped => 300.,
            Step::Provider | Step::Keys => 460.,
            Step::Model => 600.,
        }
    }

    /// A create the wizard finishes with its pending secret: the provider
    /// row and its first key arrive together at 完成, never before.
    fn uses_pending_provider(&self) -> bool {
        self.mode == Mode::New
            && matches!(self.kind, Kind::Api | Kind::OpenAi)
            && self.key_path == KeyPath::Manual
    }

    fn creates_service_provider(&self) -> bool {
        self.mode == Mode::New
            && matches!(
                self.kind,
                Kind::WorkBuddy
                    | Kind::WorkBuddyGlobal
                    | Kind::OurFreeModel
                    | Kind::OurFreeModelKilo
            )
    }

    fn final_key_name(&self) -> String {
        let trimmed = self.key_name.trim();
        if trimmed.is_empty() {
            self.pending_key_name.clone()
        } else {
            trimmed.to_owned()
        }
    }

    fn pending_secret_target(&self) -> String {
        format!(
            "{WIZARD_PENDING_KEY_PREFIX}{}\x1f{}",
            self.pending_key_token, self.pending_key_name
        )
    }

    fn model_operation_target(&self) -> bool {
        !self.provider_id.is_empty()
            || self.creates_service_provider()
            || (self.uses_pending_provider() && self.staged_pending_key)
    }

    fn provider_step_ready(&self, api: &Api, en: bool) -> Result<(), String> {
        if self.mode == Mode::Existing {
            if !self.has_existing_provider_selection() {
                return Err(required(en));
            }
            return Ok(());
        }
        let name = self.name.trim();
        if name.is_empty() {
            return Err(required(en));
        }
        if self.kind.edits_base_url() && self.endpoint.trim().is_empty() {
            return Err(required(en));
        }
        if self.kind == Kind::Api {
            let endpoint = with_url_scheme(&self.endpoint);
            if !endpoint.starts_with("https://") && !endpoint.starts_with("http://") {
                return Err(if en {
                    "The API base URL must start with https:// or http://."
                } else {
                    "接口地址需要以 https:// 或 http:// 开头。"
                }
                .into());
            }
        }
        let duplicate = snapshot_providers(api).iter().any(|provider| {
            let display = super::text(&provider["display_name"]);
            let id = super::text(&provider["id"]);
            let display = if display.is_empty() { id } else { display };
            display.trim().eq_ignore_ascii_case(name)
        });
        if duplicate {
            return Err(if en {
                "A provider with this name already exists."
            } else {
                "供应商名称已存在。"
            }
            .into());
        }
        Ok(())
    }

    fn has_existing_provider_selection(&self) -> bool {
        !self.provider_selection.trim().is_empty()
    }

    fn keys_step_ready(&self, en: bool) -> Result<(), String> {
        if self.kind == Kind::Api && self.key_path == KeyPath::Login {
            if self.relay_account_id.trim().is_empty() || self.relay_resource_id.trim().is_empty() {
                return Err(if en {
                    "Select a signed-in account and an enabled key."
                } else {
                    "请选择已登录账号和已启用的密钥。"
                }
                .into());
            }
            return Ok(());
        }
        if self.uses_pending_provider() {
            if self.key_name.trim().is_empty() || self.key_value.trim().is_empty() {
                return Err(required(en));
            }
            return Ok(());
        }
        match self.kind {
            Kind::Api if self.key_path == KeyPath::Login => Err(if en {
                "Sign in first to continue."
            } else {
                "请先完成登录后继续。"
            }
            .into()),
            Kind::OpenAi if self.key_path == KeyPath::Login => {
                if self.official_status == "signed_in" {
                    Ok(())
                } else {
                    Err(if en {
                        "Sign in first to continue."
                    } else {
                        "请先完成登录后继续。"
                    }
                    .into())
                }
            }
            _ if self.key_ready => Ok(()),
            _ => {
                if self.key_name.trim().is_empty() || self.key_value.trim().is_empty() {
                    return Err(required(en));
                }
                Ok(())
            }
        }
    }

    fn selected_model_count(&self) -> usize {
        self.selected_models.len() + self.selected_manual.len()
    }

    fn take_outcome(&mut self) -> Option<Outcome> {
        let (provider, service) = self.completed.take()?;
        Some(Outcome { provider, service })
    }

    pub(super) fn poll(&mut self, api: &mut Api) -> Option<Outcome> {
        let relay_sign_in_was_active = self.relay.sign_in_active();
        self.relay.poll(api);
        let completed_login = self.relay.take_completed_login();
        if let Some((account_id, _)) = completed_login {
            self.relay_account_id = account_id;
            self.relay_resource_id.clear();
            self.login_failure = None;
            api.refresh();
        } else if relay_sign_in_was_active
            && !self.relay.sign_in_active()
            && let Some(error) = self.relay.error()
        {
            self.login_failure = Some(error.to_owned());
        }
        self.ignored_requests.retain(|id| api.take(*id).is_none());
        self.discard_requests.retain(|id| match api.take(*id) {
            Some(Ok(value)) => {
                sync_revision(api, &value);
                false
            }
            Some(Err(_)) => false,
            None => true,
        });
        if let Some(outcome) = self.take_outcome() {
            return Some(outcome);
        }
        self.maybe_auto_save_skipped_key_step(api);
        self.maybe_auto_refresh_relay_resources(api);
        self.poll_official_auth(api);
        self.poll_workbuddy(api);
        let Some((id, job)) = self.pending.take() else {
            return None;
        };
        let Some(reply) = api.take(id) else {
            self.pending = Some((id, job));
            return None;
        };
        let en = api.english();
        let is_fetch = matches!(job, Job::FetchModels);
        match (job, reply) {
            (Job::CreateKey { key_name }, Ok(value)) => {
                sync_revision(api, &value);
                let target = format!("{}\x1f{key_name}", self.provider_id);
                self.start_secret_capability(api, key_name, target);
            }
            (Job::Capability { key_name }, Ok(value)) => {
                let Some(token) = value["secret_token"].as_str().map(str::to_owned) else {
                    self.error = Some(
                        if en {
                            "The service did not issue a secret write lease."
                        } else {
                            "服务没有签发密钥写入租约。"
                        }
                        .into(),
                    );
                    self.note_fetch_failure_if_loading();
                    return None;
                };
                let payload = json!({"secret_token":token,"value":self.key_value.trim()});
                let endpoint = if self.uses_pending_provider() {
                    "/host/secret/stage"
                } else {
                    "/host/secret/save"
                };
                let request = api.host(endpoint, payload);
                self.pending = Some((request, Job::StageSecret { key_name }));
            }
            (Job::StageSecret { key_name }, Ok(value)) => {
                sync_revision(api, &value);
                self.key_ready = true;
                self.effective_key_name.clone_from(&key_name);
                self.error = None;
                if self.uses_pending_provider() {
                    self.staged_pending_key = true;
                    if self.open {
                        self.enter_model_step(api);
                    } else {
                        self.queue_pending_discard(api);
                    }
                } else if self.open {
                    self.start_fetch(api);
                }
            }
            (Job::FetchModels, Ok(value)) => {
                sync_revision(api, &value);
                if self.open {
                    self.apply_fetch(&value);
                }
            }
            (Job::CreateProviderForFinish { add_models }, Ok(value)) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                let mut provider_id = text_of(&summary, "provider_id");
                if provider_id.is_empty() {
                    provider_id = text_of(&summary, "editor_id");
                }
                if provider_id.is_empty() {
                    provider_id = self.name.trim().to_owned();
                }
                if provider_id.is_empty() {
                    self.error = Some(required(en));
                    return None;
                }
                self.provider_id.clone_from(&provider_id);
                self.provider_selection.clone_from(&provider_id);
                self.mode = Mode::Existing;
                self.staged_pending_key = false;
                self.error = None;
                if !self.open {
                    return None;
                }
                if add_models {
                    self.start_add_models(api, provider_id);
                } else {
                    self.complete(api);
                }
            }
            (Job::CreateServiceProviderForFinish { add_models }, Ok(value)) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                let mut provider_id = text_of(&summary, "provider_id");
                if provider_id.is_empty() {
                    provider_id = text_of(&summary, "editor_id");
                }
                if provider_id.is_empty() {
                    provider_id = self.name.trim().to_owned();
                }
                if provider_id.is_empty() {
                    self.error = Some(required(en));
                    return None;
                }
                self.provider_id.clone_from(&provider_id);
                self.provider_selection.clone_from(&provider_id);
                self.mode = Mode::Existing;
                self.error = None;
                if !self.open {
                    return None;
                }
                if add_models {
                    self.start_add_models(api, provider_id);
                } else {
                    self.complete(api);
                }
            }
            (Job::AddModels, Ok(value)) => {
                sync_revision(api, &value);
                if self.kind == Kind::Api && self.key_path == KeyPath::Login {
                    let model_ids: Vec<String> = operation_summary(&value)["added_rows"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|row| row["id"].as_str().map(str::to_owned))
                        .collect();
                    if model_ids.is_empty() {
                        self.complete(api);
                    } else {
                        self.dispatch_relay_model_binding(api, &model_ids, 0);
                    }
                } else if self.open {
                    self.complete(api);
                }
            }
            (Job::DetectRelayType, Ok(value)) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                let kind = text_of(&summary, "detected_type");
                if !matches!(kind.as_str(), "newapi" | "sub2api") {
                    self.login_failure = Some(
                        if en {
                            "Could not detect the relay type. Check the URL or choose it manually."
                        } else {
                            "无法识别中转站类别。请检查 URL 或手动选择。"
                        }
                        .into(),
                    );
                    return None;
                }
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default();
                let label = self.name.trim().to_owned();
                self.relay.start_browser_login(api, json!({
                    "account_id": format!("wizard-login-{stamp:x}"),
                    "type": kind, "label": label, "origin": with_url_scheme(self.endpoint.trim()),
                    "pending_account": true, "station_name": label, "station_type": kind,
                    "station_origin": with_url_scheme(self.endpoint.trim()),
                }));
            }
            (Job::RefreshRelayResources, Ok(value)) => {
                sync_revision(api, &value);
                api.refresh();
            }
            (
                Job::CreateRelayProvider {
                    add_models,
                    import_key,
                },
                Ok(value),
            ) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                self.provider_id = text_of(&summary, "provider_id");
                if self.provider_id.is_empty() {
                    self.provider_id = self.name.trim().to_owned();
                }
                self.bind_relay_station(api, add_models, import_key);
            }
            (
                Job::BindRelayStation {
                    add_models,
                    import_key,
                },
                Ok(value),
            ) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                let bound_provider = text_of(&summary, "provider_id");
                if !bound_provider.is_empty() {
                    self.provider_id = bound_provider;
                }
                if !import_key {
                    self.complete(api);
                    return None;
                }
                let request = api.dispatch_live("provider.import_relay_key", json!({
                    "provider_id": self.provider_id,
                    "api_key_name": self.relay_resource_name(api),
                    "source": {"kind":"relay","station_id":self.relay_station_id(api),"account_id":self.relay_account_id,"resource_id":self.relay_resource_id}
                }));
                self.pending = Some((request, Job::ImportRelayKey { add_models }));
            }
            (Job::ImportRelayKey { add_models }, Ok(value)) => {
                sync_revision(api, &value);
                self.effective_key_name = relay_imported_slot_name(&value);
                if add_models {
                    self.start_add_models(api, self.provider_id.clone());
                } else {
                    self.complete(api);
                }
            }
            (Job::SelectRelayModels { model_ids, next }, Ok(value)) => {
                sync_revision(api, &value);
                if next < model_ids.len() {
                    self.dispatch_relay_model_binding(api, &model_ids, next);
                } else {
                    self.complete(api);
                }
            }
            (Job::CreateOfficialProvider, Ok(value)) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                let mut provider_id = text_of(&summary, "provider_id");
                if provider_id.is_empty() {
                    provider_id = text_of(&summary, "editor_id");
                }
                if provider_id.is_empty() {
                    provider_id = self.name.trim().to_owned();
                }
                if provider_id.is_empty() {
                    self.error = Some(required(en));
                    return None;
                }
                self.provider_id.clone_from(&provider_id);
                self.provider_selection = provider_id;
                self.mode = Mode::Existing;
                self.error = None;
                self.start_official_auth(api);
            }
            (job @ (Job::OfficialAuthStart | Job::OfficialAuthStatus), Ok(value)) => {
                sync_revision(api, &value);
                self.apply_official_auth(&value);
                if self.official_status == "signed_in" {
                    self.error = None;
                }
                let summary = operation_summary(&value);
                let label = {
                    let name = self.active_provider_name(api);
                    if name.trim().is_empty() {
                        "OpenAI".to_owned()
                    } else {
                        name
                    }
                };
                if let Some(mut request) = request_from_summary(
                    &summary,
                    &self.provider_id,
                    &self.official_account_ref,
                    "openai_login",
                    &label,
                ) {
                    request.fresh = matches!(job, Job::OfficialAuthStart);
                    self.auth_challenge_requests.push(request);
                }
            }
            (job @ (Job::OfficialAuthCancel | Job::OfficialAuthLogout), Ok(value)) => {
                sync_revision(api, &value);
                self.apply_official_auth_control(
                    matches!(job, Job::OfficialAuthLogout),
                    &operation_summary(&value),
                );
            }
            (_, Err(error)) => {
                if is_fetch {
                    if self.open {
                        self.fetch_state = FetchState::Unavailable;
                        self.fetch_detail = error;
                    }
                } else {
                    if self.open {
                        self.error = Some(error);
                    }
                    self.note_fetch_failure_if_loading();
                    if !self.open && self.staged_pending_key {
                        self.queue_pending_discard(api);
                    }
                }
            }
        }
        self.take_outcome()
    }

    fn retire_workbuddy_pending(&mut self) {
        if let Some((id, _)) = self.workbuddy_pending.take() {
            self.ignored_requests.push(id);
        }
    }

    fn start_workbuddy_status(
        &mut self,
        api: &mut Api,
        refresh: bool,
        refresh_models_on_signed_in: bool,
    ) {
        if self.workbuddy_pending.is_some() {
            return;
        }
        let request = api.operation(
            "providers_models",
            "workbuddy_status",
            workbuddy_status_payload(refresh),
        );
        self.workbuddy_pending = Some((
            request,
            WorkBuddyJob::Status {
                refresh_models_on_signed_in,
            },
        ));
    }

    fn begin_workbuddy_login(&mut self, api: &mut Api) {
        let Some(provider) = self.workbuddy_provider_key() else {
            return;
        };
        self.error = None;
        let request = api.operation(
            "providers_models",
            "workbuddy_login",
            workbuddy_login_payload(provider),
        );
        self.workbuddy_pending = Some((request, WorkBuddyJob::Login));
    }

    fn poll_workbuddy(&mut self, api: &mut Api) {
        let Some((id, job)) = self.workbuddy_pending.take() else {
            return;
        };
        let Some(reply) = api.take(id) else {
            self.workbuddy_pending = Some((id, job));
            return;
        };
        if !self.open {
            return;
        }
        let en = api.english();
        match (job, reply) {
            (WorkBuddyJob::Login, Ok(value)) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                if summary["installed"] == false {
                    self.error = Some(if en {
                        "The WorkBuddy desktop app is not installed on this machine: install it and sign in before its catalog can be read."
                    } else {
                        "本机没有安装 WorkBuddy 桌面应用：安装并登录后才能读取它的模型目录。"
                    }
                    .into());
                    return;
                }
                self.start_workbuddy_status(api, true, true);
            }
            (
                WorkBuddyJob::Status {
                    refresh_models_on_signed_in,
                },
                Ok(value),
            ) => {
                sync_revision(api, &value);
                let summary = operation_summary(&value);
                let Some(provider) = self.workbuddy_provider_key() else {
                    return;
                };
                let account = workbuddy_account_from_status(&summary, provider);
                let signed_in = account["state"] == "signed-in";
                self.workbuddy_account = Some(account);
                if refresh_models_on_signed_in
                    && signed_in
                    && self.step == Step::Model
                    && self.pending.is_none()
                {
                    self.start_fetch(api);
                }
            }
            (_, Err(error)) => {
                self.error = Some(error);
            }
        }
    }

    fn maybe_auto_save_skipped_key_step(&mut self, api: &mut Api) {
        if self.open
            && self.step == Step::Keys
            && self.key_step_skipped(api)
            && !self.relay_account_id.is_empty()
            && !self.relay_station_id(api).is_empty()
            && self.pending.is_none()
            && self.discard_requests.is_empty()
            && self.auto_saved_account != self.relay_account_id
        {
            self.auto_saved_account = self.relay_account_id.clone();
            self.error = None;
            self.begin_relay_provider_create(api, false, false);
        }
    }

    fn note_fetch_failure_if_loading(&mut self) {
        if self.step == Step::Model && self.fetch_state == FetchState::Loading {
            self.fetch_state = FetchState::Unavailable;
        }
    }

    fn maybe_auto_refresh_relay_resources(&mut self, api: &mut Api) {
        if !self.open
            || self.step != Step::Keys
            || self.kind != Kind::Api
            || self.key_path != KeyPath::Login
            || self.pending.is_some()
            || !self.discard_requests.is_empty()
            || self.relay.sign_in_active()
            || self.key_step_skipped(api)
        {
            return;
        }
        let accounts = signed_in_accounts_for_origin(
            &relay_account_rows(api),
            &with_url_scheme(self.endpoint.trim()),
        );
        let Some(account) = accounts
            .into_iter()
            .find(|account| text_of(account, "id") == self.relay_account_id)
        else {
            return;
        };
        if text_of(&account, "resource_status") != "idle"
            || self
                .auto_refreshed_relay_accounts
                .contains(&self.relay_account_id)
        {
            return;
        }
        self.auto_refreshed_relay_accounts
            .insert(self.relay_account_id.clone());
        let request = api.operation(
            "relay_accounts",
            "resources.refresh",
            json!({"account_id": self.relay_account_id}),
        );
        self.pending = Some((request, Job::RefreshRelayResources));
    }

    fn begin_model_step(&mut self, api: &mut Api) {
        self.enter_model_step(api);
    }

    fn enter_model_step(&mut self, api: &mut Api) {
        self.step = Step::Model;
        self.error = None;
        self.models.clear();
        self.selected_models.clear();
        self.manual_models.clear();
        self.selected_manual.clear();
        self.model_name.clear();
        self.upstream_model.clear();
        self.fetch_state = FetchState::Loading;
        self.fetch_detail.clear();
        if self.is_workbuddy() {
            self.start_workbuddy_status(api, false, false);
        }
        if self.kind == Kind::Api && self.key_path == KeyPath::Login {
            let Some(resource) = self.relay_resource(api) else {
                self.fetch_state = FetchState::Unavailable;
                self.fetch_detail = required(api.english());
                return;
            };
            let choices: Vec<ModelChoice> = resource["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|model| {
                    let id = model
                        .as_str()
                        .map(str::trim)
                        .unwrap_or_else(|| model["id"].as_str().unwrap_or_default().trim());
                    (!id.is_empty()).then(|| ModelChoice {
                        id: id.to_owned(),
                        label: model["name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .unwrap_or(id)
                            .to_owned(),
                        capabilities: Value::Null,
                    })
                })
                .collect();
            self.models = choices;
            self.selected_models.clear();
            self.fetch_state = if self.models.is_empty() {
                FetchState::Empty
            } else {
                FetchState::Ready
            };
            return;
        }
        if self.uses_pending_provider() {
            self.provider_id.clear();
            self.key_ready = true;
            self.effective_key_name = self.final_key_name();
            self.start_fetch(api);
            return;
        }
        self.key_ready = false;
        self.effective_key_name.clear();
        if self.mode == Mode::Existing {
            self.provider_id = self.provider_selection.clone();
            self.continue_key_setup(api);
            return;
        }
        self.start_fetch(api);
    }

    fn continue_key_setup(&mut self, api: &mut Api) {
        if self.kind != Kind::Api || self.key_path != KeyPath::Manual {
            self.start_fetch(api);
            return;
        }
        let provider = snapshot_providers(api)
            .into_iter()
            .find(|provider| super::text(&provider["id"]) == self.provider_id);
        let selected_existing = !self.key_selection.is_empty()
            && provider
                .as_ref()
                .and_then(|provider| provider["key_states"].as_array())
                .is_some_and(|keys| {
                    keys.iter().any(|key| {
                        text_of(key, "id") == self.key_selection && key["configured"] == true
                    })
                });
        if selected_existing {
            let name = provider
                .as_ref()
                .and_then(|provider| provider["key_states"].as_array())
                .and_then(|keys| {
                    keys.iter()
                        .find(|key| text_of(key, "id") == self.key_selection)
                })
                .map(|key| text_of(key, "name"))
                .unwrap_or_default();
            self.effective_key_name = name;
            self.key_ready = true;
            self.start_fetch(api);
            return;
        }
        let key_name = self.key_name.trim().to_owned();
        if key_name.is_empty() {
            self.error = Some(required(api.english()));
            self.note_fetch_failure_if_loading();
            return;
        }
        self.effective_key_name.clone_from(&key_name);
        let existing_slot = provider
            .as_ref()
            .and_then(|provider| provider["key_states"].as_array())
            .is_some_and(|keys| keys.iter().any(|key| text_of(key, "name") == key_name));
        let target = format!("{}\x1f{key_name}", self.provider_id);
        if existing_slot {
            self.start_secret_capability(api, key_name, target);
            return;
        }
        self.key_ready = false;
        let request = api.dispatch_live(
            "provider.key_add",
            json!({"provider_id": self.provider_id, "name": key_name}),
        );
        self.pending = Some((request, Job::CreateKey { key_name }));
    }

    fn start_secret_capability(&mut self, api: &mut Api, key_name: String, target: String) {
        let request = api.host(
            "/host/secret/capability",
            json!({
                "domain": "providers_models",
                "field": "api_key",
                "target": target,
            }),
        );
        self.pending = Some((request, Job::Capability { key_name }));
    }

    fn start_fetch(&mut self, api: &mut Api) {
        self.fetch_state = FetchState::Loading;
        self.fetch_detail.clear();
        let request = match self.kind {
            Kind::Api if self.key_path == KeyPath::Login => {
                if self.relay_resource_id.trim().is_empty() {
                    self.fetch_state = FetchState::Unavailable;
                    self.fetch_detail = required(api.english());
                    return;
                }
                self.fetch_state = FetchState::Unavailable;
                self.fetch_detail = if api.english() {
                    "Relay models are refreshed with account resources."
                } else {
                    "中转站模型随账号资源刷新。"
                }
                .into();
                return;
            }
            Kind::WorkBuddy => api.operation(
                "providers_models",
                "workbuddy_models",
                json!({"provider": "workbuddy", "refresh": true}),
            ),
            Kind::WorkBuddyGlobal => api.operation(
                "providers_models",
                "workbuddy_models",
                json!({"provider": "workbuddy-global", "refresh": true}),
            ),
            Kind::OurFreeModel => api.operation(
                "providers_models",
                "our_free_model_models",
                json!({"provider": "our-free-model", "refresh": true}),
            ),
            Kind::OurFreeModelKilo => api.operation(
                "providers_models",
                "our_free_model_models",
                json!({"provider": "our-free-model-kilo", "refresh": true}),
            ),
            _ if self.uses_pending_provider() => {
                if !self.staged_pending_key {
                    self.fetch_state = FetchState::Unavailable;
                    self.fetch_detail = required(api.english());
                    return;
                }
                let key_name = if self.effective_key_name.trim().is_empty() {
                    self.final_key_name()
                } else {
                    self.effective_key_name.clone()
                };
                self.effective_key_name.clone_from(&key_name);
                api.operation(
                    "providers_models",
                    "providers.fetch_models",
                    json!({
                        "pending_provider": {
                            "pending_api_key": self.pending_key_token,
                            "name": self.name.trim(),
                            "api_base": with_url_scheme(self.endpoint.trim()),
                            "api_key_name": key_name,
                        }
                    }),
                )
            }
            _ => {
                if self.provider_id.is_empty() {
                    self.fetch_state = FetchState::Unavailable;
                    self.fetch_detail = required(api.english());
                    return;
                }
                let mut payload = json!({
                    "provider_id": self.provider_id,
                    "api_key_name": if self.effective_key_name.is_empty() {
                        Value::Null
                    } else {
                        json!(self.effective_key_name)
                    },
                });
                if self.is_official_login() && !self.official_account_ref.is_empty() {
                    payload["account_ref"] = json!(self.official_account_ref);
                }
                api.operation("providers_models", "providers.fetch_models", payload)
            }
        };
        self.pending = Some((request, Job::FetchModels));
    }

    fn apply_fetch(&mut self, value: &Value) {
        let summary = operation_summary(value);
        if self.is_workbuddy()
            && text_of(&summary, "operation") == "workbuddy_models"
            && summary["status"]["state"]
                .as_str()
                .is_some_and(|state| !state.is_empty())
        {
            self.workbuddy_account = Some(summary["status"].clone());
        }
        let available = summary["available"] == true || summary["ok"] == true;
        let detail = text_of(&summary, "detail");
        if !available {
            self.fetch_state = FetchState::Unavailable;
            self.fetch_detail = detail;
            return;
        }
        let mut choices = Vec::new();
        for item in summary["models"].as_array().into_iter().flatten() {
            let id = if let Some(id) = item.as_str() {
                id.trim().to_owned()
            } else {
                text_of(item, "id").trim().to_owned()
            };
            if id.is_empty() {
                continue;
            }
            let label = if let Some(label) = item.as_str() {
                label.to_owned()
            } else {
                let name = text_of(item, "name");
                let public = text_of(item, "publicName");
                if !name.is_empty() {
                    name
                } else if !public.is_empty() {
                    public
                } else {
                    id.clone()
                }
            };
            let label = if self.is_workbuddy() {
                item["creditMultiplier"]
                    .as_f64()
                    .filter(|rate| rate.is_finite() && *rate >= 0.)
                    .map(|rate| format!("{label} · x{rate:.2}"))
                    .unwrap_or(label)
            } else {
                label
            };
            if !choices.iter().any(|choice: &ModelChoice| choice.id == id) {
                let capabilities = summary["model_capabilities"][id.as_str()]
                    .as_object()
                    .filter(|capabilities| !capabilities.is_empty())
                    .map(|capabilities| Value::Object(capabilities.clone()))
                    .unwrap_or(Value::Null);
                choices.push(ModelChoice {
                    id,
                    label,
                    capabilities,
                });
            }
        }
        let previous = std::mem::take(&mut self.selected_models);
        self.selected_models = previous
            .into_iter()
            .filter(|id| choices.iter().any(|choice| choice.id == *id))
            .collect();
        self.models = choices;
        self.fetch_state = if self.models.is_empty() {
            FetchState::Empty
        } else {
            FetchState::Ready
        };
        self.fetch_detail.clear();
    }

    fn apply_official_auth(&mut self, value: &Value) {
        let summary = operation_summary(value);
        let status = text_of(&summary, "auth_status");
        if !status.is_empty() {
            self.official_status = status;
        }
        let account_ref = text_of(&summary, "account_ref");
        if !account_ref.is_empty() {
            self.official_account_ref = account_ref;
        }
        let verification_uri = text_of(&summary, "verification_uri");
        if !verification_uri.is_empty() {
            self.official_verification_uri = verification_uri;
        }
        let user_code = text_of(&summary, "user_code");
        if !user_code.is_empty() {
            self.official_user_code = user_code;
        }
        if self.official_status == "authorizing" {
            self.official_poll_next =
                Some(web_time::Instant::now() + std::time::Duration::from_secs(1));
        } else {
            self.official_poll_next = None;
        }
    }

    fn apply_official_auth_control(&mut self, logout: bool, summary: &Value) {
        let status = text_of(summary, "auth_status");
        self.official_status = if status.is_empty() {
            "signed_out".into()
        } else {
            status
        };
        self.official_verification_uri.clear();
        self.official_user_code.clear();
        self.official_poll_next = None;
        if logout {
            self.official_account_ref.clear();
        }
        self.error = None;
    }

    fn start_official_auth(&mut self, api: &mut Api) {
        let mut payload = json!({"provider_id": self.provider_id});
        if !self.official_account_ref.is_empty() {
            payload["account_ref"] = json!(self.official_account_ref);
        }
        let request = api.operation("providers_models", "service_provider.auth_start", payload);
        self.pending = Some((request, Job::OfficialAuthStart));
    }

    fn begin_official_login(&mut self, api: &mut Api) {
        if !self.provider_id.is_empty() {
            self.start_official_auth(api);
            return;
        }
        let request = api.dispatch_live(
            "service_provider.add",
            json!({"kind":"openai_login","name":self.name.trim()}),
        );
        self.pending = Some((request, Job::CreateOfficialProvider));
    }

    fn poll_official_auth(&mut self, api: &mut Api) {
        if self.pending.is_some()
            || !self.is_official_login()
            || self.official_status != "authorizing"
            || self.provider_id.is_empty()
        {
            return;
        }
        if self
            .official_poll_next
            .is_some_and(|time| web_time::Instant::now() < time)
        {
            return;
        }
        let mut payload = json!({"provider_id": self.provider_id});
        if !self.official_account_ref.is_empty() {
            payload["account_ref"] = json!(self.official_account_ref);
        }
        let request = api.operation("providers_models", "service_provider.auth_status", payload);
        self.pending = Some((request, Job::OfficialAuthStatus));
    }

    fn model_rows(&self) -> Vec<Value> {
        let mut rows = Vec::new();
        for model in &self.models {
            if self.selected_models.contains(&model.id) {
                let mut row = json!({
                    "name": model.id,
                    "upstream_model": model.id,
                    "enabled": true,
                    "order": 0,
                });
                if let Some(capabilities) = model.capabilities.as_object() {
                    let target = row.as_object_mut().unwrap();
                    for (key, value) in capabilities {
                        if matches!(
                            key.as_str(),
                            "supports_responses_web_search"
                                | "supports_web_search"
                                | "supports_responses_compaction"
                                | "supports_codex_persistent_mode"
                                | "codex_persistent_turn_budget"
                        ) {
                            target.insert(key.clone(), value.clone());
                        }
                    }
                }
                if !self.effective_key_name.is_empty()
                    && !(self.kind == Kind::Api && self.key_path == KeyPath::Login)
                {
                    row["api_key_name"] = json!(self.effective_key_name);
                }
                rows.push(row);
            }
        }
        for model in &self.manual_models {
            if self.selected_manual.contains(&model.id) {
                let mut row = json!({
                    "name": model.name,
                    "upstream_model": model.upstream,
                    "enabled": true,
                    "order": 0,
                });
                if !self.effective_key_name.is_empty()
                    && !(self.kind == Kind::Api && self.key_path == KeyPath::Login)
                {
                    row["api_key_name"] = json!(self.effective_key_name);
                }
                rows.push(row);
            }
        }
        rows
    }

    fn start_add_models(&mut self, api: &mut Api, provider_id: String) {
        let en = api.english();
        let rows = self.model_rows();
        if rows.is_empty() {
            self.error = Some(
                if en {
                    "Select at least one model to continue."
                } else {
                    "请至少选择一个模型。"
                }
                .into(),
            );
            return;
        }
        let request = api.dispatch_live(
            "model.add_many",
            json!({"provider_id": provider_id, "models": rows}),
        );
        self.pending = Some((request, Job::AddModels));
    }

    fn dispatch_relay_model_binding(&mut self, api: &mut Api, model_ids: &[String], index: usize) {
        let Some(model_id) = model_ids.get(index) else {
            self.complete(api);
            return;
        };
        let request = api.dispatch_live(
            "model.select_relay_resource",
            relay_model_binding_payload(
                &self.provider_id,
                model_id,
                &self.relay_station_id(api),
                &self.relay_account_id,
                &self.relay_resource_id,
            ),
        );
        self.pending = Some((
            request,
            Job::SelectRelayModels {
                model_ids: model_ids.to_vec(),
                next: index + 1,
            },
        ));
    }

    fn dispatch_provider_add(&mut self, api: &mut Api, add_models: bool) {
        let payload = provider_add_payload(
            self.name.trim(),
            &with_url_scheme(self.endpoint.trim()),
            &self.final_key_name(),
            &self.pending_key_token,
            self.kind == Kind::Api,
        );
        let request = api.dispatch_live("provider.add", payload);
        self.pending = Some((request, Job::CreateProviderForFinish { add_models }));
    }

    fn dispatch_service_provider_add(&mut self, api: &mut Api, add_models: bool) {
        let mut payload = json!({
            "kind": self.kind.service_kind().unwrap_or_default(),
            "name": self.name.trim(),
            "models": []
        });
        if self.kind == Kind::OurFreeModelKilo {
            payload["channel"] = json!("kilo");
        }
        let request = api.dispatch_live("service_provider.add", payload);
        self.pending = Some((request, Job::CreateServiceProviderForFinish { add_models }));
    }

    fn begin_finish(&mut self, api: &mut Api) {
        let en = api.english();
        self.error = None;
        if self.selected_model_count() == 0 {
            self.error = Some(
                if en {
                    "Select at least one model to continue."
                } else {
                    "请至少选择一个模型。"
                }
                .into(),
            );
            return;
        }
        if self.kind == Kind::Api && self.key_path == KeyPath::Login {
            self.begin_relay_provider_create(api, true, true);
        } else if self.uses_pending_provider() {
            if !self.staged_pending_key {
                self.error = Some(
                    if en {
                        "The staged API key is unavailable."
                    } else {
                        "暂存的 API 密钥不可用。"
                    }
                    .into(),
                );
                return;
            }
            self.dispatch_provider_add(api, true);
        } else if self.creates_service_provider() {
            self.dispatch_service_provider_add(api, true);
        } else if self.provider_id.is_empty() {
            self.error = Some(required(en));
        } else {
            self.start_add_models(api, self.provider_id.clone());
        }
    }

    fn complete(&mut self, api: &mut Api) {
        let provider = self.provider_id.clone();
        self.staged_pending_key = false;
        self.open = false;
        self.pending = None;
        self.retire_workbuddy_pending();
        self.error = None;
        self.login_failure = None;
        api.refresh();
        self.completed = Some((provider, Service::Completed));
    }

    fn queue_pending_discard(&mut self, api: &mut Api) {
        if !self.staged_pending_key {
            return;
        }
        self.staged_pending_key = false;
        let token = self.pending_key_token.clone();
        let request = api.operation(
            "providers_models",
            "provider.discard_pending_key",
            json!({"pending_api_key": token}),
        );
        self.discard_requests.push(request);
    }

    fn discard_and_close(&mut self, api: &mut Api) {
        self.open = false;
        self.completed = None;
        self.error = None;
        self.login_failure = None;
        self.retire_workbuddy_pending();
        self.relay.cancel_login(api);
        if matches!(
            self.pending.as_ref().map(|(_, job)| job),
            Some(Job::StageSecret { .. })
        ) {
            // Wait for the in-flight write before discarding what it lands.
            return;
        }
        if matches!(
            self.pending.as_ref().map(|(_, job)| job),
            Some(Job::CreateProviderForFinish { .. } | Job::CreateServiceProviderForFinish { .. })
        ) {
            // The provider create is already on the wire; let its answer retire
            // this closed wizard instead of racing it with a discard.
            return;
        }
        self.queue_pending_discard(api);
        if let Some((id, _)) = self.pending.take() {
            self.ignored_requests.push(id);
        }
        self.key_ready = false;
        self.effective_key_name.clear();
    }

    fn retire_official_status_poll(&mut self) {
        if matches!(
            self.pending.as_ref().map(|(_, job)| job),
            Some(Job::OfficialAuthStatus)
        ) && let Some((id, _)) = self.pending.take()
        {
            self.ignored_requests.push(id);
        }
    }

    fn retire_background_pending(&mut self) {
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, job)| job.busy_kind() == JobBusyKind::Background)
            && let Some((id, _)) = self.pending.take()
        {
            self.ignored_requests.push(id);
        }
    }

    fn leave_model_step(&mut self, api: &mut Api) {
        if self.uses_pending_provider() && self.provider_id.is_empty() {
            self.queue_pending_discard(api);
        }
        if matches!(
            self.pending.as_ref().map(|(_, job)| job),
            Some(Job::FetchModels)
        ) && let Some((id, _)) = self.pending.take()
        {
            self.ignored_requests.push(id);
        }
        self.fetch_state = FetchState::Idle;
        self.fetch_detail.clear();
        self.models.clear();
        self.selected_models.clear();
        self.manual_models.clear();
        self.selected_manual.clear();
        self.model_name.clear();
        self.upstream_model.clear();
        self.key_ready = false;
        self.effective_key_name.clear();
        self.error = None;
    }

    fn steps(&self, en: bool, skipped: bool) -> Vec<&'static str> {
        let mut steps = vec![if en { "Provider" } else { "供应商" }];
        if self.kind.needs_key_step() {
            steps.push(if skipped {
                if en {
                    "Account confirmation"
                } else {
                    "账号确认"
                }
            } else if en {
                "Keys"
            } else {
                "密钥"
            });
        }
        if !skipped {
            steps.push(if en { "Model" } else { "模型" });
        }
        steps
    }

    fn step_index(&self, skipped: bool) -> usize {
        match self.step {
            Step::Provider => 0,
            Step::Keys => 1,
            Step::Model => {
                if self.kind.needs_key_step() && !skipped {
                    2
                } else {
                    1
                }
            }
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, api: &mut Api) -> Option<Outcome> {
        self.poll(api);
        if self.open && self.is_official_login() && self.official_status == "authorizing" {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        if let Some(mut confirm) = self.logout_confirm.take() {
            let (keep, pending) = confirm.show(ctx, api);
            if keep {
                self.logout_confirm = Some(confirm);
            } else if let Some(id) = pending {
                self.pending = Some((id, Job::OfficialAuthLogout));
            }
        }
        if !self.open {
            return self.take_outcome();
        }
        let en = api.english();
        let skipped = self.key_step_skipped(api);
        let height = if ctx.embed_viewports()
            && self.step == Step::Provider
            && self.kind == Kind::Api
            && self.mode == Mode::New
        {
            316.
        } else {
            self.window_height(skipped)
        };
        if (self.last_height - height).abs() > 0.5 {
            self.last_height = height;
            #[cfg(not(target_arch = "wasm32"))]
            {
                let viewport_id =
                    egui::ViewportId::from_hash_of(("provider-wizard", "provider-wizard"));
                ctx.send_viewport_cmd_to(
                    viewport_id,
                    egui::ViewportCommand::InnerSize(Vec2::new(WINDOW_WIDTH, height)),
                );
            }
        }
        let title = if en {
            "Configure provider"
        } else {
            "配置供应商"
        };
        let mut viewport = ChildViewport::new(
            "provider-wizard",
            "provider-wizard",
            title,
            [WINDOW_WIDTH, height],
            [540., 420.],
            true,
        );
        viewport.margin = [0, 0];

        let busy = WizardBusyState::from_wizard(self, api);
        let mut action = WizardAction::None;
        let ((), window_closed) = viewport.show(ctx, |ui, native| {
            let mut full = ui.available_rect_before_wrap();
            // Capture keyboard ownership before a popup or text field can surrender focus.
            let default_enter = kit::default_enter(ui);
            let escape = !egui::Popup::is_any_open(ui.ctx())
                && ui.input(|input| input.key_pressed(egui::Key::Escape));
            let buttons = self.footer_buttons(api, en, busy);
            let rows = footer_rows(ui, &buttons, full.width());
            let extra_height = (rows.len().saturating_sub(1) as f32) * (kit::ANSWER_HEIGHT + 6.);
            if !native {
                full.set_width(ui.available_width().min(WINDOW_WIDTH));
                full.set_height(height + extra_height);
                ui.allocate_rect(full, egui::Sense::hover());
            }
            let status_height =
                if full.width() < 470. && (self.error.is_some() || self.login_failure.is_some()) {
                    36.
                } else {
                    0.
                };
            let footer = Rect::from_min_max(
                Pos2::new(
                    full.left(),
                    full.bottom() - FOOTER_HEIGHT - extra_height - status_height,
                ),
                full.max,
            );
            let body = Rect::from_min_max(full.min, Pos2::new(full.right(), footer.top()));
            let form_width = (body.width() - if body.width() < 450. { 16. } else { 48. })
                .clamp(240., FORM_WIDTH);
            let form_x = body.center().x - form_width / 2.;

            let mut body_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(body)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            self.draw_content(
                &mut body_ui,
                api,
                form_x,
                form_width,
                footer.top(),
                en,
                skipped,
                busy,
                &mut action,
            );
            let mut footer_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(footer)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            self.draw_footer(&mut footer_ui, &rows, default_enter, escape, &mut action);
        });

        if window_closed {
            self.discard_and_close(api);
            return None;
        }
        match action {
            WizardAction::None => {}
            WizardAction::Close => {
                self.discard_and_close(api);
                return None;
            }
            WizardAction::Advance if busy.can_start_action() => {
                self.retire_background_pending();
                match self.step {
                    Step::Provider => {
                        if let Err(error) = self.provider_step_ready(api, en) {
                            self.error = Some(error);
                        } else {
                            self.error = None;
                            if self.mode == Mode::New && self.kind == Kind::Api {
                                self.endpoint = with_url_scheme(&self.endpoint);
                                if self.provider_id.is_empty()
                                    && self.key_path == KeyPath::Manual
                                    && relay_station_at_endpoint(api, &self.endpoint).is_some()
                                {
                                    self.key_path = KeyPath::Login;
                                }
                            }
                            if self.kind.needs_key_step() {
                                if self.mode == Mode::Existing {
                                    self.provider_id = self.provider_selection.clone();
                                }
                                if self.key_name.is_empty() {
                                    self.key_name = suggest_key_name(api);
                                }
                                self.step = Step::Keys;
                            } else {
                                self.begin_model_step(api);
                            }
                        }
                    }
                    Step::Keys => {
                        if self.mode == Mode::Existing {
                            self.provider_id = self.provider_selection.clone();
                        }
                        if let Err(error) = self.keys_step_ready(en) {
                            self.error = Some(error);
                        } else if self.uses_pending_provider() && self.discard_requests.is_empty() {
                            self.error = None;
                            self.key_ready = false;
                            self.effective_key_name = self.final_key_name();
                            let key_name = self.final_key_name();
                            let target = self.pending_secret_target();
                            self.start_secret_capability(api, key_name, target);
                        } else {
                            if self.mode == Mode::New {
                                self.provider_id.clear();
                            }
                            self.error = None;
                            self.begin_model_step(api);
                        }
                    }
                    Step::Model => self.begin_finish(api),
                }
            }
            WizardAction::Advance => {}
            WizardAction::Back if busy.can_start_back() => {
                self.error = None;
                self.login_failure = None;
                if busy.is_sign_in_active() {
                    self.relay.cancel_login(api);
                } else {
                    match self.step {
                        Step::Keys => self.step = Step::Provider,
                        Step::Model => {
                            self.leave_model_step(api);
                            self.step = if self.kind.needs_key_step() {
                                Step::Keys
                            } else {
                                Step::Provider
                            };
                        }
                        Step::Provider => {}
                    }
                }
            }
            WizardAction::Back => {}
            WizardAction::CancelRelaySignIn => {
                if busy.is_sign_in_active() {
                    self.login_failure = None;
                    self.relay.cancel_login(api);
                }
            }
            WizardAction::WorkBuddyLogin => {
                if busy.can_start_action() && !busy.is_workbuddy_busy() {
                    self.begin_workbuddy_login(api);
                }
            }
            WizardAction::Refresh => {
                if busy.can_start_action()
                    && self.pending.is_none()
                    && self.discard_requests.is_empty()
                {
                    self.start_fetch(api);
                }
            }
            WizardAction::RelayLogin => {
                if busy.can_start_action() {
                    self.retire_background_pending();
                    self.error = None;
                    let request = api.dispatch(
                        "relay_accounts",
                        "detect_type",
                        json!({"origin":with_url_scheme(self.endpoint.trim())}),
                    );
                    self.pending = Some((request, Job::DetectRelayType));
                }
            }
            WizardAction::RelayRefresh => {
                if busy.can_start_action() && !self.relay_account_id.is_empty() {
                    self.retire_background_pending();
                    self.error = None;
                    let request = api.dispatch(
                        "relay_accounts",
                        "resources.refresh",
                        json!({"account_id":self.relay_account_id,"force":true}),
                    );
                    self.pending = Some((request, Job::RefreshRelayResources));
                }
            }
            WizardAction::OfficialLogin => {
                self.retire_official_status_poll();
                if self.pending.is_none() {
                    self.error = None;
                    self.begin_official_login(api);
                }
            }
            WizardAction::OfficialCancel => {
                self.retire_official_status_poll();
                if self.pending.is_none() && !self.provider_id.is_empty() {
                    let mut payload = json!({"provider_id": self.provider_id});
                    if !self.official_account_ref.is_empty() {
                        payload["account_ref"] = json!(self.official_account_ref);
                    }
                    self.error = None;
                    let request =
                        api.operation("providers_models", "service_provider.auth_cancel", payload);
                    self.pending = Some((request, Job::OfficialAuthCancel));
                }
            }
            WizardAction::OfficialLogout => {
                self.retire_official_status_poll();
                if self.pending.is_none() && !self.provider_id.is_empty() {
                    let name = self.active_provider_name(api);
                    let (title, message) = if en {
                        (
                            "Sign out of every account?".to_owned(),
                            format!(
                                "Every account of {name} is signed out, and its routes stop answering until you sign one in again."
                            ),
                        )
                    } else {
                        (
                            "退出全部账号的登录？".to_owned(),
                            format!(
                                "{name} 下的账号将全部退出，在你重新登录之前，它的线路不会再作答。"
                            ),
                        )
                    };
                    self.logout_confirm = Some(Confirm::with_details(
                        title,
                        message,
                        if en { "Sign out" } else { "退出登录" }.to_owned(),
                        if en { "Cancel" } else { "取消" }.to_owned(),
                        "service_provider.auth_logout",
                        json!({"provider_id": self.provider_id}),
                    ));
                }
            }
            WizardAction::FinishWithoutModels if busy.can_start_action() => {
                self.retire_background_pending();
                if self.kind == Kind::Api && self.key_path == KeyPath::Login {
                    self.error = None;
                    self.begin_relay_provider_create(api, false, true);
                } else if self.uses_pending_provider() {
                    if !self.staged_pending_key {
                        self.error = Some(
                            if en {
                                "The staged API key is unavailable."
                            } else {
                                "暂存的 API 密钥不可用。"
                            }
                            .into(),
                        );
                    } else {
                        self.error = None;
                        self.dispatch_provider_add(api, false);
                    }
                } else if self.creates_service_provider() {
                    self.error = None;
                    self.dispatch_service_provider_add(api, false);
                } else if !self.provider_id.is_empty() {
                    self.complete(api);
                }
            }
            WizardAction::FinishWithoutModels => {}
            WizardAction::FinishProviderOnly if busy.can_start_action() => {
                self.retire_background_pending();
                if self.kind == Kind::Api
                    && self.key_path == KeyPath::Login
                    && !self.relay_account_id.is_empty()
                {
                    self.error = None;
                    self.begin_relay_provider_create(api, false, false);
                }
            }
            WizardAction::FinishProviderOnly => {}
        }
        if self.open {
            self.relay.show_overlays(ctx, api);
        }
        // The poll at the top of `show` already ran this frame; a second
        // full poll repeated every relay probe and projection for nothing.
        self.take_outcome()
    }

    fn begin_relay_provider_create(&mut self, api: &mut Api, add_models: bool, import_key: bool) {
        if self.mode == Mode::Existing {
            self.provider_id.clone_from(&self.provider_selection);
            self.bind_relay_station(api, add_models, import_key);
            return;
        }
        let request = api.dispatch_live(
            "provider.add",
            json!({"provider": {
                "name": self.name.trim(),
                "api_base": with_url_scheme(self.endpoint.trim()),
                "auth_kind": "api_key",
                "enabled": true,
                "api_keys": [],
                "create_default_api_key": false
            }}),
        );
        self.pending = Some((
            request,
            Job::CreateRelayProvider {
                add_models,
                import_key,
            },
        ));
    }

    fn bind_relay_station(&mut self, api: &mut Api, add_models: bool, import_key: bool) {
        let request = api.dispatch_live(
            "provider.select_relay_station",
            json!({
                "provider_id": self.provider_id,
                "station_id": self.relay_station_id(api)
            }),
        );
        self.pending = Some((
            request,
            Job::BindRelayStation {
                add_models,
                import_key,
            },
        ));
    }

    fn draw_progress(
        &self,
        ui: &mut egui::Ui,
        form_x: f32,
        form_width: f32,
        en: bool,
        skipped: bool,
    ) {
        let steps = self.steps(en, skipped);
        let active = self.step_index(skipped);
        let y = ui.max_rect().top() + CONTENT_TOP;
        let semibold = crate::semibold_font(crate::UI_FONT_SIZE);
        let mut x = form_x;
        for (index, label) in steps.iter().enumerate() {
            let center = Pos2::new(x + 10., y + 11.);
            let active_step = index == active;
            let done = index < active;
            ui.painter().circle_filled(
                center,
                9.5,
                if active_step {
                    ui.tokens().menu_active()
                } else {
                    ui.tokens().background
                },
            );
            ui.painter().circle_stroke(
                center,
                8.9,
                if active_step || done {
                    Stroke::new(1.4_f32, ui.tokens().primary)
                } else {
                    Stroke::new(1.2_f32, ui.tokens().border)
                },
            );
            ui.painter().text(
                center,
                Align2::CENTER_CENTER,
                format!("{}", index + 1),
                semibold.clone(),
                if active_step {
                    ui.tokens().menu_ink(true)
                } else {
                    ui.tokens().muted_foreground
                },
            );
            x += 27.;
            let font = if active_step {
                semibold.clone()
            } else {
                FontId::proportional(13.)
            };
            let galley = ui.painter().layout_no_wrap(
                (*label).to_owned(),
                font,
                if active_step {
                    ui.tokens().foreground
                } else {
                    ui.tokens().muted_foreground
                },
            );
            let text_width = galley.size().x;
            ui.painter().galley(
                Pos2::new(x, y + 11. - galley.size().y / 2.),
                galley,
                if active_step {
                    ui.tokens().foreground
                } else {
                    ui.tokens().muted_foreground
                },
            );
            x += text_width + 18.;
        }
        let _ = form_width;
    }

    fn draw_content(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        form_x: f32,
        form_width: f32,
        footer_top: f32,
        en: bool,
        skipped: bool,
        busy: WizardBusyState,
        action: &mut WizardAction,
    ) {
        self.draw_progress(ui, form_x, form_width, en, skipped);
        if busy.is_sign_in_active() {
            self.draw_sign_in_panel(ui, form_x, form_width, en, action);
            return;
        }
        let body_busy = busy.is_wizard_busy();
        match self.step {
            Step::Provider => {
                self.draw_provider_step(ui, api, form_x, form_width, en, body_busy, action)
            }
            Step::Keys => self.draw_keys_step(ui, api, form_x, form_width, en, busy, action),
            Step::Model => {
                self.draw_model_step(ui, api, form_x, form_width, footer_top, en, busy, action)
            }
        }
    }

    fn draw_sign_in_panel(
        &self,
        ui: &mut egui::Ui,
        form_x: f32,
        form_width: f32,
        en: bool,
        action: &mut WizardAction,
    ) {
        let station = relay_origin_display(&self.endpoint);
        let station = if station.is_empty() {
            if en { "N/A" } else { "不适用" }
        } else {
            station.as_str()
        };
        let title = if en { "Sign in" } else { "登录" };
        let hint = if en {
            "The station opened its sign-in page in its own window; finish there and this window returns by itself."
        } else {
            "站点登录页已在单独的窗口中打开，请在那里完成登录；成功后自动返回。"
        };
        let cancel_label = if en {
            "Stop signing in"
        } else {
            "停止登录"
        };
        let inner_width = (form_width - 32.).max(0.);
        let hint_galley = layout_hint(ui, hint, inner_width);
        let hint_height = hint_galley.size().y + 4.;
        let content_height = 30. + 8. + 19. + 8. + hint_height + 8. + 30.;
        let panel_height = (content_height + 36.).max(160.);
        let panel = Rect::from_min_size(
            Pos2::new(form_x, ui.max_rect().top() + FORM_TOP),
            Vec2::new(form_width, panel_height),
        );
        ui.painter().rect_filled(panel, 7., ui.tokens().background);
        ui.painter().rect_stroke(
            panel,
            7.,
            Stroke::new(1.0_f32, ui.tokens().border),
            egui::StrokeKind::Inside,
        );
        let inner_x = panel.left() + 16.;
        let mut y = panel.top() + 18. + ((panel.height() - 36. - content_height) / 2.).max(0.);

        let row_center = y + 15.;
        crate::spinner::paint(
            ui,
            Pos2::new(inner_x + crate::spinner::SIZE / 2., row_center),
            crate::spinner::SIZE,
            ui.tokens().foreground,
        );
        let title_galley = ui.painter().layout_no_wrap(
            title.to_owned(),
            crate::semibold_font(crate::UI_FONT_SIZE),
            ui.tokens().foreground,
        );
        ui.painter().galley(
            Pos2::new(
                inner_x + crate::spinner::SIZE + 8.,
                row_center - title_galley.size().y / 2.,
            ),
            title_galley,
            ui.tokens().foreground,
        );
        y += 30. + 8.;

        paint_truncated_text(
            ui,
            Rect::from_min_size(Pos2::new(inner_x, y), Vec2::new(inner_width, 19.)),
            station,
            FontId::proportional(12.),
            ui.tokens().muted_foreground,
            Some(15.),
        );
        y += 19. + 8.;
        ui.painter().galley(
            Pos2::new(inner_x, y + 2.),
            hint_galley,
            ui.tokens().muted_foreground,
        );
        y += hint_height + 8.;

        let cancel = Button::secondary(cancel_label);
        let slot = Rect::from_min_size(
            Pos2::new(inner_x, y),
            Vec2::new(cancel.measured_width(ui).max(72.), 30.),
        );
        if cancel.at(ui, slot, "cancel-relay-sign-in").clicked() {
            *action = WizardAction::CancelRelaySignIn;
        }
    }

    fn draw_provider_step(
        &mut self,
        ui: &mut egui::Ui,
        api: &Api,
        form_x: f32,
        form_width: f32,
        en: bool,
        busy: bool,
        _action: &mut WizardAction,
    ) {
        let mut y = ui.max_rect().top() + FORM_TOP;
        let kind_labels: Vec<String> = Kind::ALL
            .iter()
            .map(|kind| kind.label(en).to_owned())
            .collect();
        let kind_index = Kind::ALL
            .iter()
            .position(|kind| *kind == self.kind)
            .unwrap_or(0);
        draw_label(
            ui,
            form_x,
            y,
            form_width,
            if en {
                "Provider type"
            } else {
                "供应商类型"
            },
            false,
        );
        if let Some(index) = draw_picker(
            ui,
            Rect::from_min_size(Pos2::new(form_x, y + 22.), Vec2::new(form_width, 20.)),
            &kind_labels,
            kind_index,
            !busy,
            "provider-wizard-kind",
        ) && !busy
        {
            self.reset_for_kind(Kind::ALL[index], api);
        }
        y += ROW_PITCH;

        if self.kind.auth_path_selectable() && self.mode == Mode::New {
            let labels = [
                if en {
                    "Web sign-in (recommended)"
                } else {
                    "网页登录（推荐）"
                }
                .to_owned(),
                if en {
                    "Custom API key"
                } else {
                    "自定义 API 密钥"
                }
                .to_owned(),
            ];
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Authentication" } else { "认证方式" },
                false,
            );
            let selected = if self.key_path == KeyPath::Login {
                0
            } else {
                1
            };
            if let Some(index) = draw_picker(
                ui,
                Rect::from_min_size(Pos2::new(form_x, y + 22.), Vec2::new(form_width, 20.)),
                &labels,
                selected,
                !busy,
                "provider-wizard-auth-path",
            ) && !busy
            {
                self.key_path = if index == 0 {
                    KeyPath::Login
                } else {
                    KeyPath::Manual
                };
                self.key_selection.clear();
                self.key_ready = false;
                self.error = None;
                self.login_failure = None;
            }
            y += ROW_PITCH;
        }

        let options = provider_options(api, self.kind);
        if !options.is_empty() {
            if self.mode == Mode::Existing
                && !options.iter().any(|(id, _)| *id == self.provider_selection)
            {
                self.provider_selection = options[0].0.clone();
            }
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Source" } else { "来源" },
                false,
            );
            let selected = if self.mode == Mode::New { 0 } else { 1 };
            if let Some(index) = draw_segmented(
                ui,
                Rect::from_min_size(Pos2::new(form_x, y + 22.), Vec2::new(form_width, 20.)),
                &[
                    if en {
                        "Add new provider"
                    } else {
                        "添加新供应商"
                    },
                    if en {
                        "Select provider"
                    } else {
                        "选择供应商"
                    },
                ],
                selected,
                !busy,
                "provider-wizard-source",
            ) && !busy
            {
                if index == 0 {
                    self.mode = Mode::New;
                    self.provider_selection.clear();
                    if !self.kind.default_name().is_empty() {
                        self.name = unique_service_name(api, self.kind.default_name());
                        self.name_suggestion = self.name.clone();
                    }
                } else {
                    self.mode = Mode::Existing;
                    self.provider_selection = options[0].0.clone();
                    if let Some((_, label)) = options.first() {
                        self.name = label.clone();
                    }
                }
                self.error = None;
            }
            y += ROW_PITCH;
        }

        if self.mode == Mode::Existing {
            let labels: Vec<String> = options.iter().map(|(_, label)| label.clone()).collect();
            let selected = options
                .iter()
                .position(|(id, _)| *id == self.provider_selection)
                .unwrap_or(0);
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en {
                    "Select provider"
                } else {
                    "选择供应商"
                },
                true,
            );
            if let Some(index) = draw_picker(
                ui,
                Rect::from_min_size(Pos2::new(form_x, y + 22.), Vec2::new(form_width, 20.)),
                &labels,
                selected,
                !busy && !labels.is_empty(),
                "provider-wizard-existing",
            ) && !busy
            {
                if let Some((id, label)) = options.get(index) {
                    self.provider_selection.clone_from(id);
                    self.provider_id.clone_from(id);
                    self.name.clone_from(label);
                }
            }
            y += ROW_PITCH;
            if let Some((id, _)) = options
                .iter()
                .find(|(id, _)| *id == self.provider_selection)
                && let Some(provider) = snapshot_providers(api)
                    .into_iter()
                    .find(|provider| super::text(&provider["id"]) == *id)
            {
                let endpoint = super::text(&provider["endpoint"]);
                let endpoint = if endpoint.is_empty() {
                    super::text(&provider["api_base"])
                } else {
                    endpoint
                };
                draw_hint(
                    ui,
                    form_x,
                    y + 10.,
                    form_width,
                    if endpoint.is_empty() {
                        if en { "Not available" } else { "暂无" }
                    } else {
                        endpoint
                    },
                );
            }
            return;
        }

        if self.kind.shows_base_url() {
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Base URL" } else { "基础 URL" },
                true,
            );
            let rect = Rect::from_min_size(Pos2::new(form_x, y + 19.), Vec2::new(form_width, 26.));
            let editable = self.kind.edits_base_url() && !busy;
            let previous = self.endpoint.clone();
            let response = place(ui, rect, |ui| {
                native_text_field(
                    ui,
                    "provider-wizard-base-url",
                    &mut self.endpoint,
                    form_width,
                    editable,
                    "https://api.example.com/v1",
                )
            });
            text_field_accessibility(
                &response,
                editable,
                &self.endpoint,
                "https://api.example.com/v1",
                if en { "Base URL" } else { "基础 URL" },
            );
            if response.changed() && self.kind == Kind::Api {
                self.login_failure = None;
                let suggested = suggested_provider_name(&self.endpoint);
                if !suggested.is_empty()
                    && (self.name.trim().is_empty() || self.name == self.name_suggestion)
                {
                    self.name = suggested.clone();
                    self.name_suggestion = suggested;
                }
            }
            if response.lost_focus() && self.kind == Kind::Api {
                let normalized = with_url_scheme(&self.endpoint);
                if normalized != previous {
                    self.endpoint = normalized;
                    self.login_failure = None;
                }
            }
            y += ROW_PITCH;
        }

        draw_label(
            ui,
            form_x,
            y,
            form_width,
            if en {
                "Provider name"
            } else {
                "供应商名称"
            },
            true,
        );
        let rect = Rect::from_min_size(Pos2::new(form_x, y + 19.), Vec2::new(form_width, 26.));
        let response = place(ui, rect, |ui| {
            native_text_field(
                ui,
                "provider-wizard-name",
                &mut self.name,
                form_width,
                !busy,
                if en { "e.g. OpenAI" } else { "例如 OpenAI" },
            )
        });
        text_field_accessibility(
            &response,
            !busy,
            &self.name,
            if en { "e.g. OpenAI" } else { "例如 OpenAI" },
            if en {
                "Provider name"
            } else {
                "供应商名称"
            },
        );
        if response.changed() {
            self.name_suggestion.clear();
        }
        y += ROW_PITCH;

        if self.kind != Kind::Api && self.kind.shows_base_url() {
            draw_hint(
                ui,
                form_x,
                y + 10.,
                form_width,
                if en {
                    "This type uses the service's own address; the URL cannot be changed."
                } else {
                    "此类型使用服务自身的地址，无法修改 URL。"
                },
            );
        } else if self.kind == Kind::OpenAi && self.key_path == KeyPath::Login {
            draw_hint(
                ui,
                form_x,
                y + 10.,
                form_width,
                if en {
                    "Sign in on the official page that opens; no separate API key is needed."
                } else {
                    "在弹出的官方页面完成登录即可，无需单独配置 API 密钥。"
                },
            );
        } else if matches!(self.kind, Kind::WorkBuddy | Kind::WorkBuddyGlobal) {
            draw_hint(
                ui,
                form_x,
                y + 10.,
                form_width,
                if en {
                    "Models are served through the installed WorkBuddy desktop app's sign-in. The next step lists its catalog and creates the models you choose."
                } else {
                    "模型通过已安装的 WorkBuddy 桌面应用登录提供服务。下一步会列出它的模型目录，并把选中的模型随供应商一起创建。"
                },
            );
        } else if matches!(self.kind, Kind::OurFreeModel | Kind::OurFreeModelKilo) {
            draw_hint(
                ui,
                form_x,
                y + 10.,
                form_width,
                if en {
                    "The bundled free-model integration provides these models. Pick what this provider should carry; no account or key is required."
                } else {
                    "内置免费模型集成会提供这些模型。选择此供应商要承载的模型即可，无需填写账号或密钥。"
                },
            );
        }
    }

    fn draw_keys_step(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        form_x: f32,
        form_width: f32,
        en: bool,
        busy: WizardBusyState,
        action: &mut WizardAction,
    ) {
        let wizard_busy = busy.is_wizard_busy();
        let login_busy = busy.is_login_busy();
        let resources_busy = busy.is_resources_busy();
        let provider_name = self.active_provider_name(api);
        if self.key_step_skipped(api) {
            let accounts = signed_in_accounts_for_origin(
                &relay_account_rows(api),
                &with_url_scheme(self.endpoint.trim()),
            );
            if !accounts
                .iter()
                .any(|account| text_of(account, "id") == self.relay_account_id)
            {
                self.relay_account_id = accounts
                    .first()
                    .map(|account| text_of(account, "id").to_owned())
                    .unwrap_or_default();
                self.relay_resource_id.clear();
            }
            draw_section_header(
                ui,
                form_x,
                ui.max_rect().top() + FORM_TOP,
                form_width,
                if en {
                    "Account confirmation"
                } else {
                    "账号确认"
                },
                "",
            );
            let mut y = ui.max_rect().top() + FORM_TOP + 34.;
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Account" } else { "账号" },
                false,
            );
            let account_label = self
                .relay_account(api)
                .map(|account| {
                    let username = text_of(&account, "username").to_owned();
                    if username.is_empty() {
                        text_of(&account, "label").to_owned()
                    } else {
                        username
                    }
                })
                .unwrap_or_default();
            let galley = ui.painter().layout_no_wrap(
                account_label,
                FontId::proportional(13.),
                ui.tokens().foreground,
            );
            ui.painter().galley(
                Pos2::new(form_x, y + 24. - galley.size().y / 2.),
                galley,
                ui.tokens().foreground,
            );
            y += ROW_PITCH;
            draw_hint(
                ui,
                form_x,
                y,
                form_width,
                if en {
                    "Password saved and automatic grouping enabled. Keys are arranged one at a time in the background."
                } else {
                    "已记住密码并开启自动分组，密钥将在后台逐个整理。"
                },
            );
            y += 34.;
            draw_hint(
                ui,
                form_x,
                y,
                form_width,
                if en {
                    "Saving the provider and linking this station automatically. This window closes after saving. Key grouping continues in the background."
                } else {
                    "正在自动保存供应商并关联站点，保存后将关闭向导。密钥整理会在后台继续。"
                },
            );
            return;
        }
        draw_section_header(
            ui,
            form_x,
            ui.max_rect().top() + FORM_TOP,
            form_width,
            if en { "Keys" } else { "密钥" },
            &provider_name,
        );
        let mut y = ui.max_rect().top() + FORM_TOP + 34.;
        if self.kind == Kind::Api && self.key_path == KeyPath::Login {
            let accounts = signed_in_accounts_for_origin(
                &relay_account_rows(api),
                &with_url_scheme(self.endpoint.trim()),
            );
            if !accounts
                .iter()
                .any(|account| text_of(account, "id") == self.relay_account_id)
            {
                self.relay_account_id = accounts
                    .first()
                    .map(|account| text_of(account, "id"))
                    .unwrap_or_default();
                self.relay_resource_id.clear();
            }
            let account = accounts
                .iter()
                .find(|account| text_of(account, "id") == self.relay_account_id)
                .cloned();
            let bottom = ui.max_rect().bottom() - 10.;
            if let Some(account) = account.as_ref() {
                let login_label = if en {
                    "Sign In Another Account"
                } else {
                    "登录新账号"
                };
                let refresh_label = if en { "Refresh Resources" } else { "刷新" };
                let login = Button::secondary(login_label)
                    .icon(&lucide::LOG_IN)
                    .busy(login_busy);
                let refresh = Button::secondary(refresh_label)
                    .icon(&lucide::REFRESH_CW)
                    .busy(resources_busy);
                let login_width = login.measured_width(ui);
                let refresh_width = refresh.measured_width(ui);
                let actions_width = login_width + refresh_width + 6.;
                let stacked = form_width < actions_width + 130.;
                let picker_width = if stacked {
                    form_width
                } else {
                    form_width - actions_width - 10.
                };
                if accounts.len() > 1 {
                    let labels: Vec<String> = accounts
                        .iter()
                        .map(|account| {
                            format!(
                                "{} · {}",
                                relay_account_display_name(account),
                                if en { "Signed in" } else { "已登录" }
                            )
                        })
                        .collect();
                    let selected = accounts
                        .iter()
                        .position(|account| text_of(account, "id") == self.relay_account_id)
                        .unwrap_or(0);
                    if let Some(index) = draw_picker(
                        ui,
                        Rect::from_min_size(
                            Pos2::new(form_x, y + 2.),
                            Vec2::new(picker_width, 26.),
                        ),
                        &labels,
                        selected,
                        !wizard_busy,
                        "provider-wizard-relay-account",
                    ) && !wizard_busy
                    {
                        if let Some(account) = accounts.get(index) {
                            self.relay_account_id = text_of(account, "id");
                            self.relay_resource_id.clear();
                            self.error = None;
                        }
                    }
                } else {
                    kit::truncated_line(
                        ui,
                        Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(picker_width, 30.)),
                        &relay_account_display_name(account),
                        FontId::proportional(13.),
                        ui.tokens().muted_foreground,
                    );
                }
                if stacked {
                    y += 32.;
                }
                // Keep both commands reachable even when the sheet is narrower than their full labels.
                let scale = ((form_width - 6.) / (login_width + refresh_width)).min(1.);
                let login_width = login_width * scale;
                let refresh_width = refresh_width * scale;
                let login_rect = Rect::from_min_size(
                    Pos2::new(form_x + form_width - login_width, y + 2.),
                    Vec2::new(login_width, kit::BUTTON_HEIGHT),
                );
                let refresh_rect = Rect::from_min_size(
                    Pos2::new(login_rect.left() - refresh_width - 6., y + 2.),
                    Vec2::new(refresh_width, kit::BUTTON_HEIGHT),
                );
                if login
                    .enabled(
                        busy.relay_action_enabled(login_busy, !self.endpoint.trim().is_empty()),
                    )
                    .at(ui, login_rect, "relay-login-another")
                    .clicked()
                {
                    *action = WizardAction::RelayLogin;
                }
                if refresh
                    .enabled(
                        busy.relay_action_enabled(resources_busy, !self.endpoint.trim().is_empty()),
                    )
                    .at(ui, refresh_rect, "relay-refresh")
                    .clicked()
                    && !self.relay_account_id.is_empty()
                {
                    *action = WizardAction::RelayRefresh;
                }
                y += 40.;
                let card_height = (bottom - y).clamp(72., 120.);
                let card =
                    Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(form_width, card_height));
                if login_busy || resources_busy {
                    ui.painter().rect_stroke(
                        card,
                        7.,
                        Stroke::new(1.0_f32, ui.tokens().border),
                        egui::StrokeKind::Inside,
                    );
                    let label = if en {
                        "Loading keys…"
                    } else {
                        "正在读取密钥…"
                    };
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(card)
                            .layout(egui::Layout::top_down(egui::Align::Center)),
                    );
                    child.add_space((card_height - 24.) / 2.);
                    child.horizontal(|ui| {
                        crate::spinner::show(ui);
                        ui.label(
                            RichText::new(label)
                                .size(12.)
                                .color(ui.tokens().muted_foreground),
                        );
                    });
                } else {
                    let resources = enabled_relay_resources(Some(account));
                    if !resources
                        .iter()
                        .any(|resource| text_of(resource, "id") == self.relay_resource_id)
                    {
                        self.relay_resource_id = resources
                            .first()
                            .map(|resource| text_of(resource, "id"))
                            .unwrap_or_default();
                    }
                    if resources.is_empty() {
                        ui.painter().rect_stroke(
                            card,
                            7.,
                            Stroke::new(1.0_f32, ui.tokens().border),
                            egui::StrokeKind::Inside,
                        );
                        draw_hint_in_rect(ui, card, &empty_relay_keys_hint(Some(account), en));
                    } else {
                        let hint = if en {
                            format!(
                                "{} available keys found. Pick the one to add models with.",
                                resources.len()
                            )
                        } else {
                            format!(
                                "发现 {} 个可用密钥，请选择用于添加模型的一项。",
                                resources.len()
                            )
                        };
                        draw_hint(ui, form_x, y, form_width, &hint);
                        let list_rect = Rect::from_min_max(
                            Pos2::new(form_x, y + 22.),
                            Pos2::new(form_x + form_width, y + card_height),
                        );
                        ui.painter().rect_stroke(
                            list_rect,
                            7.,
                            Stroke::new(1.0_f32, ui.tokens().border),
                            egui::StrokeKind::Inside,
                        );
                        let mut list_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(list_rect.shrink2(Vec2::new(8., 6.)))
                                .layout(egui::Layout::top_down(egui::Align::Min)),
                        );
                        let mut picked = None;
                        list_ui.spacing_mut().item_spacing.y = 4.;
                        crate::scroll::PersistentVertical::new()
                            .id_salt("provider-wizard-relay-resources")
                            .auto_shrink([false, false])
                            .show_rows(&mut list_ui, 24., resources.len(), |ui, visible| {
                                for resource in &resources[visible] {
                                    let id = text_of(resource, "id");
                                    let label = relay_resource_choice_label(account, resource, en);
                                    let selected = id == self.relay_resource_id;
                                    if super::native_radio(ui, &label, selected, !wizard_busy)
                                        .clicked()
                                        && !wizard_busy
                                    {
                                        picked = Some(id);
                                    }
                                }
                            });
                        if let Some(id) = picked {
                            self.relay_resource_id = id;
                            self.error = None;
                        }
                    }
                }
            } else {
                let card_height = (bottom - y).clamp(72., 120.);
                let rect =
                    Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(form_width, card_height));
                ui.painter().rect_stroke(
                    rect,
                    7.,
                    Stroke::new(1.0_f32, ui.tokens().border),
                    egui::StrokeKind::Inside,
                );
                let galley = ui.painter().layout(
                    empty_relay_keys_hint(None, en),
                    FontId::proportional(12.),
                    ui.tokens().muted_foreground,
                    rect.width() - 32.,
                );
                let text_height = galley.size().y;
                let label = if en { "Sign In" } else { "登录" };
                let top = rect.center().y - (text_height + 12. + kit::BUTTON_HEIGHT) / 2.;
                let text_width = galley.size().x;
                ui.painter().galley(
                    Pos2::new(rect.center().x - text_width / 2., top),
                    galley,
                    ui.tokens().muted_foreground,
                );
                let login = Button::primary(label)
                    .icon(&lucide::LOG_IN)
                    .busy(login_busy);
                let width = login.measured_width(ui).max(60.);
                let button_rect = Rect::from_min_size(
                    Pos2::new(rect.center().x - width / 2., top + text_height + 12.),
                    Vec2::new(width, kit::BUTTON_HEIGHT),
                );
                if login
                    .enabled(
                        busy.relay_action_enabled(login_busy, !self.endpoint.trim().is_empty()),
                    )
                    .at(ui, button_rect, "relay-login")
                    .clicked()
                {
                    *action = WizardAction::RelayLogin;
                }
            }
            return;
        }
        if self.kind == Kind::Api {
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Add via" } else { "添加方式" },
                false,
            );
            let selected = if self.key_path == KeyPath::Manual {
                0
            } else {
                1
            };
            if let Some(index) = draw_segmented(
                ui,
                Rect::from_min_size(Pos2::new(form_x, y + 22.), Vec2::new(form_width, 20.)),
                &[
                    if en {
                        "Pick or add a key manually"
                    } else {
                        "手动选择/添加密钥"
                    },
                    if en {
                        "Web sign-in"
                    } else {
                        "网页登录获取"
                    },
                ],
                selected,
                !wizard_busy,
                "provider-wizard-key-path",
            ) && !wizard_busy
            {
                self.key_path = if index == 0 {
                    KeyPath::Manual
                } else {
                    KeyPath::Login
                };
                self.key_ready = false;
                self.error = None;
                self.login_failure = None;
            }
            y += ROW_PITCH;
        }
        if self.key_path == KeyPath::Login {
            draw_hint(
                ui,
                form_x,
                y,
                form_width,
                if self.kind == Kind::OpenAi {
                    if en {
                        "Signing in to the official account is all that is needed; no separate API key is required."
                    } else {
                        "登录官方账号后即可使用登录凭据，无需单独配置 API 密钥。"
                    }
                } else if en {
                    "No signed-in account yet. After signing in, the keys this station provides appear here."
                } else {
                    "还没有已登录账号。登录后，这里会列出该站点提供的密钥。"
                },
            );
            if self.is_official_login() {
                let status = match self.official_status.as_str() {
                    "signed_in" => {
                        if en {
                            "Signed in"
                        } else {
                            "已登录"
                        }
                    }
                    "authorizing" => {
                        if en {
                            "Waiting for sign-in"
                        } else {
                            "正在等待登录"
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
                };
                let status_y = y + 52.;
                let (button, command) = match self.official_status.as_str() {
                    "signed_in" => (
                        Button::secondary(if en { "Sign out" } else { "退出登录" }),
                        WizardAction::OfficialLogout,
                    ),
                    "authorizing" => (
                        Button::secondary(if en {
                            "Stop signing in"
                        } else {
                            "停止登录"
                        }),
                        WizardAction::OfficialCancel,
                    ),
                    _ => (
                        Button::primary(if en { "Sign in" } else { "登录" }),
                        WizardAction::OfficialLogin,
                    ),
                };
                let width = button.measured_width(ui).max(72.);
                let button_rect = Rect::from_min_size(
                    Pos2::new(form_x + form_width - width, status_y),
                    Vec2::new(width, 30.),
                );
                kit::truncated_line(
                    ui,
                    Rect::from_min_size(
                        Pos2::new(form_x, status_y),
                        Vec2::new((form_width - width - 8.).max(0.), 30.),
                    ),
                    status,
                    FontId::proportional(13.),
                    ui.tokens().muted_foreground,
                );
                if button
                    .enabled(!wizard_busy)
                    .at(ui, button_rect, command)
                    .clicked()
                {
                    *action = command;
                }
            }
            return;
        }

        let options = key_options(api, &self.provider_id, self.mode == Mode::Existing);
        let labels: Vec<String> = options.iter().map(|(_, label)| label.clone()).collect();
        let selected = options
            .iter()
            .position(|(id, _)| *id == self.key_selection)
            .unwrap_or(0);
        draw_label(
            ui,
            form_x,
            y,
            form_width,
            if en {
                "Select an API key"
            } else {
                "选择 API 密钥"
            },
            true,
        );
        if let Some(index) = draw_picker(
            ui,
            Rect::from_min_size(Pos2::new(form_x, y + 22.), Vec2::new(form_width, 20.)),
            &labels,
            selected,
            !wizard_busy && !labels.is_empty(),
            "provider-wizard-key-choice",
        ) && !wizard_busy
        {
            if let Some((id, label)) = options.get(index) {
                self.key_selection.clone_from(id);
                if id.is_empty() {
                    self.key_name = suggest_key_name(api);
                    self.key_value.clear();
                    self.key_ready = false;
                } else {
                    self.key_name.clone_from(label);
                    self.key_ready = snapshot_providers(api)
                        .into_iter()
                        .find(|provider| super::text(&provider["id"]) == self.provider_id)
                        .and_then(|provider| provider["key_states"].as_array().cloned())
                        .is_some_and(|keys| {
                            keys.iter()
                                .any(|key| text_of(key, "id") == *id && key["configured"] == true)
                        });
                }
                self.error = None;
            }
        }
        y += ROW_PITCH;

        draw_label(
            ui,
            form_x,
            y,
            form_width,
            if en { "Key name" } else { "密钥名称" },
            true,
        );
        let rect = Rect::from_min_size(Pos2::new(form_x, y + 19.), Vec2::new(form_width, 26.));
        let response = place(ui, rect, |ui| {
            native_text_field(
                ui,
                "provider-wizard-key-name",
                &mut self.key_name,
                form_width,
                !wizard_busy && self.key_selection.is_empty(),
                if en {
                    "Random word, editable"
                } else {
                    "随机词，可修改"
                },
            )
        });
        text_field_accessibility(
            &response,
            !wizard_busy && self.key_selection.is_empty(),
            &self.key_name,
            if en {
                "Random word, editable"
            } else {
                "随机词，可修改"
            },
            if en { "Key name" } else { "密钥名称" },
        );
        y += ROW_PITCH;

        if self.key_ready && !self.key_selection.is_empty() {
            draw_hint(ui, form_x, y + 8., form_width, &self.key_name);
        } else {
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Key value" } else { "密钥值" },
                true,
            );
            let rect = Rect::from_min_size(Pos2::new(form_x, y + 19.), Vec2::new(form_width, 26.));
            let response = place(ui, rect, |ui| {
                native_text_field(
                    ui,
                    "provider-wizard-key-value",
                    &mut self.key_value,
                    form_width,
                    !wizard_busy,
                    if en {
                        "Paste the API key"
                    } else {
                        "粘贴 API 密钥"
                    },
                )
            });
            text_field_accessibility(
                &response,
                !wizard_busy,
                &self.key_value,
                if en {
                    "Paste the API key"
                } else {
                    "粘贴 API 密钥"
                },
                if en { "Key value" } else { "密钥值" },
            );
        }
    }

    fn active_provider_name(&self, api: &Api) -> String {
        if self.mode == Mode::Existing && !self.provider_selection.is_empty() {
            if let Some(provider) = snapshot_providers(api)
                .into_iter()
                .find(|provider| super::text(&provider["id"]) == self.provider_selection)
            {
                let name = super::text(&provider["display_name"]);
                if !name.is_empty() {
                    return name.to_owned();
                }
                return self.provider_selection.clone();
            }
        }
        self.name.trim().to_owned()
    }

    fn relay_account(&self, api: &Api) -> Option<Value> {
        relay_account_rows(api)
            .into_iter()
            .find(|account| text_of(account, "id") == self.relay_account_id)
    }

    fn relay_resource(&self, api: &Api) -> Option<Value> {
        self.relay_account(api)?["resources"]
            .as_array()?
            .iter()
            .find(|resource| text_of(resource, "id") == self.relay_resource_id)
            .cloned()
    }

    fn relay_station_id(&self, api: &Api) -> String {
        self.relay_account(api)
            .map(|account| text_of(&account, "station_id"))
            .unwrap_or_default()
    }

    fn relay_resource_name(&self, api: &Api) -> String {
        self.relay_resource(api)
            .map(|resource| text_of(&resource, "name"))
            .unwrap_or_default()
    }

    fn draw_model_step(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        form_x: f32,
        form_width: f32,
        footer_top: f32,
        en: bool,
        busy: WizardBusyState,
        action: &mut WizardAction,
    ) {
        let wizard_busy = busy.is_wizard_busy();
        let provider_name = self.active_provider_name(api);
        draw_section_header(
            ui,
            form_x,
            ui.max_rect().top() + FORM_TOP,
            form_width,
            if en { "Models" } else { "模型" },
            &format!(
                "{}: {}",
                if en {
                    "Provider name"
                } else {
                    "供应商名称"
                },
                provider_name
            ),
        );
        let mut y = ui.max_rect().top() + FORM_TOP + 42.;
        if matches!(self.kind, Kind::WorkBuddy | Kind::WorkBuddyGlobal) {
            y += self.draw_workbuddy_model_block(ui, form_x, form_width, y, en, busy, action);
        } else if matches!(self.kind, Kind::OurFreeModel | Kind::OurFreeModelKilo) {
            draw_hint(
                ui,
                form_x,
                y,
                form_width,
                if en {
                    "The bundled free-model integration provides these models. Pick what this provider should carry and finish."
                } else {
                    "内置免费模型集成会提供这些模型。选择此供应商要承载的模型并完成即可。"
                },
            );
            y += 26.;
        }

        let refresh_label = if en {
            "Refresh model list"
        } else {
            "刷新模型列表"
        };
        let refresh = Button::secondary(refresh_label).icon(&lucide::REFRESH_CW);
        let refresh_width = refresh.measured_width(ui);
        let refresh_rect = Rect::from_min_size(
            Pos2::new(form_x + form_width - refresh_width, y),
            Vec2::new(refresh_width, kit::BUTTON_HEIGHT),
        );
        kit::truncated_line(
            ui,
            Rect::from_min_size(
                Pos2::new(form_x, y),
                Vec2::new(
                    (form_width - refresh_width - 6.).max(0.),
                    kit::BUTTON_HEIGHT,
                ),
            ),
            if en {
                "Discovered models"
            } else {
                "发现的模型"
            },
            crate::semibold_font(crate::UI_FONT_SIZE),
            ui.tokens().foreground,
        );
        if refresh
            .enabled(!wizard_busy && self.model_operation_target())
            .at(ui, refresh_rect, "refresh-models")
            .clicked()
        {
            *action = WizardAction::Refresh;
        }
        y += 28.;

        let list_height = if self.manual_models.is_empty() {
            168.
        } else {
            116.
        };
        let list_rect =
            Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(form_width, list_height));
        ui.painter().rect_stroke(
            list_rect,
            5.,
            Stroke::new(1.0_f32, ui.tokens().border),
            egui::StrokeKind::Inside,
        );
        match self.fetch_state {
            FetchState::Loading => {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(list_rect.shrink(8.))
                        .layout(egui::Layout::top_down(egui::Align::Center)),
                );
                child.add_space(list_height / 2. - 14.);
                crate::spinner::show(&mut child);
                child.label(if en {
                    "Fetching available models…"
                } else {
                    "正在获取可用模型…"
                });
            }
            FetchState::Ready => {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(list_rect.shrink(6.))
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                crate::scroll::PersistentVertical::new()
                    .id_salt("provider-wizard-model-list")
                    .auto_shrink([false, false])
                    .show_rows(&mut child, 22., self.models.len(), |ui, visible| {
                        for model in &self.models[visible] {
                            let mut checked = self.selected_models.contains(&model.id);
                            let response = super::native_checkbox(
                                ui,
                                &mut checked,
                                &model.label,
                                !wizard_busy,
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Checkbox,
                                    !wizard_busy,
                                    checked,
                                    &model.label,
                                )
                            });
                            if response.clicked() {
                                if checked {
                                    self.selected_models.insert(model.id.clone());
                                } else {
                                    self.selected_models.remove(&model.id);
                                }
                                self.error = None;
                            }
                        }
                    });
            }
            FetchState::Empty => draw_hint_in_rect(
                ui,
                list_rect,
                if en {
                    "No models discovered. Add one or more manually below."
                } else {
                    "没有发现可用模型。可在下方手动添加一个或多个模型。"
                },
            ),
            FetchState::Unavailable => {
                if !self.is_workbuddy() || self.workbuddy_signed_in() {
                    let message = if !self.fetch_detail.is_empty() {
                        self.fetch_detail.as_str()
                    } else if en {
                        "The provider's model list is unavailable."
                    } else {
                        "无法读取该供应商的模型列表。"
                    };
                    draw_hint_in_rect(ui, list_rect, message);
                }
            }
            FetchState::Idle => {}
        }
        y += list_height + 12.;

        ui.painter().text(
            Pos2::new(form_x, y + 11.),
            Align2::LEFT_CENTER,
            if en {
                "Manual models"
            } else {
                "手动添加的模型"
            },
            crate::semibold_font(crate::UI_FONT_SIZE),
            ui.tokens().foreground,
        );
        y += 24.;
        let mut removed = None;
        for index in 0..self.manual_models.len() {
            let model = self.manual_models[index].clone();
            let name_width = ((form_width - kit::TOOL_SIZE - 12.) * 0.5).min(214.);
            let row =
                Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(name_width, kit::TOOL_SIZE));
            let mut checked = self.selected_manual.contains(&model.id);
            let label = model.name.clone();
            // Place the checkbox at the row's own rect: allocated from the
            // body's cursor it stacked at the dialog's top-left instead.
            let response = place(ui, row, |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(row));
                super::native_checkbox(ui, &mut checked, &label, !wizard_busy)
            });
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::Checkbox,
                    !wizard_busy,
                    checked,
                    &model.name,
                )
            });
            if response.clicked() {
                if checked {
                    self.selected_manual.insert(model.id);
                } else {
                    self.selected_manual.remove(&model.id);
                }
            }
            let remove_rect = Rect::from_min_size(
                Pos2::new(form_x + form_width - kit::TOOL_SIZE, y),
                Vec2::splat(kit::TOOL_SIZE),
            );
            let upstream_rect = Rect::from_min_max(
                row.right_top() + Vec2::new(6., 0.),
                remove_rect.left_bottom() - Vec2::new(6., 0.),
            );
            kit::truncated_line(
                ui,
                upstream_rect,
                &model.upstream,
                FontId::proportional(12.),
                ui.tokens().muted_foreground,
            );
            let remove_label = if en {
                format!("Remove {}", model.name)
            } else {
                format!("移除{}", model.name)
            };
            if kit::tool_at(
                ui,
                remove_rect,
                ("remove-manual-model", model.id),
                &lucide::MINUS,
                &remove_label,
                !wizard_busy,
            )
            .clicked()
            {
                removed = Some((index, model.id));
            }
            y += 26.;
        }
        if let Some((index, id)) = removed {
            self.manual_models.remove(index);
            self.selected_manual.remove(&id);
        }
        if (footer_top - 14.) - y > 100. {
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Model name" } else { "模型名称" },
                false,
            );
            let rect = Rect::from_min_size(Pos2::new(form_x, y + 19.), Vec2::new(form_width, 26.));
            let response = place(ui, rect, |ui| {
                native_text_field(
                    ui,
                    "provider-wizard-model-name",
                    &mut self.model_name,
                    form_width,
                    !wizard_busy,
                    if en {
                        "Name shown to clients"
                    } else {
                        "展示给客户端的名称"
                    },
                )
            });
            text_field_accessibility(
                &response,
                !wizard_busy,
                &self.model_name,
                if en {
                    "Name shown to clients"
                } else {
                    "展示给客户端的名称"
                },
                if en { "Model name" } else { "模型名称" },
            );
            y += ROW_PITCH;
            draw_label(
                ui,
                form_x,
                y,
                form_width,
                if en { "Upstream model" } else { "上游模型" },
                false,
            );
            let rect = Rect::from_min_size(Pos2::new(form_x, y + 19.), Vec2::new(form_width, 26.));
            let response = place(ui, rect, |ui| {
                native_text_field(
                    ui,
                    "provider-wizard-upstream-model",
                    &mut self.upstream_model,
                    form_width,
                    !wizard_busy,
                    if en {
                        "Model name used by the provider"
                    } else {
                        "供应商使用的模型名称"
                    },
                )
            });
            text_field_accessibility(
                &response,
                !wizard_busy,
                &self.upstream_model,
                if en {
                    "Model name used by the provider"
                } else {
                    "供应商使用的模型名称"
                },
                if en { "Upstream model" } else { "上游模型" },
            );
            y += ROW_PITCH;
            let add = Button::secondary(if en {
                "Add to pending list"
            } else {
                "添加到待选列表"
            })
            .icon(&lucide::PLUS);
            let add_rect = Rect::from_min_size(
                Pos2::new(form_x, y - 4.),
                Vec2::new(add.measured_width(ui).min(form_width), kit::BUTTON_HEIGHT),
            );
            if add
                .enabled(!wizard_busy)
                .at(ui, add_rect, "add-pending-model")
                .clicked()
            {
                let name = self.model_name.trim().to_owned();
                let upstream = self.upstream_model.trim().to_owned();
                if name.is_empty() || upstream.is_empty() {
                    self.error = Some(
                        if en {
                            "Enter both the model name and upstream model."
                        } else {
                            "模型名称和上游模型需要成对填写。"
                        }
                        .into(),
                    );
                } else if !self
                    .manual_models
                    .iter()
                    .any(|model| model.name == name && model.upstream == upstream)
                {
                    let id = self.next_manual_id;
                    self.next_manual_id += 1;
                    self.manual_models.push(ManualModel { id, name, upstream });
                    self.selected_manual.insert(id);
                    self.model_name.clear();
                    self.upstream_model.clear();
                    self.error = None;
                }
            }
        }
    }

    fn draw_workbuddy_model_block(
        &self,
        ui: &mut egui::Ui,
        form_x: f32,
        form_width: f32,
        mut y: f32,
        en: bool,
        busy: WizardBusyState,
        action: &mut WizardAction,
    ) -> f32 {
        let start = y;
        let account = self.workbuddy_account.as_ref();
        let signed_in = self.workbuddy_signed_in();
        let workbuddy_busy = busy.is_workbuddy_busy();
        let status = if signed_in {
            if en { "Signed in" } else { "已登录" }
        } else if workbuddy_busy {
            if en { "Loading..." } else { "正在加载…" }
        } else if en {
            "Signed out"
        } else {
            "未登录"
        };
        let open_label = if en {
            "Open WorkBuddy"
        } else {
            "打开 WorkBuddy"
        };
        let enabled = busy.workbuddy_action_enabled();
        let open = Button::secondary(open_label)
            .icon(&lucide::EXTERNAL_LINK)
            .enabled(enabled)
            .busy(workbuddy_busy);
        let button_width = open.measured_width(ui).max(72.);
        let status_width = (form_width - button_width - 8.).max(0.);
        paint_truncated_text(
            ui,
            Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(status_width, 30.)),
            status,
            FontId::proportional(13.),
            ui.tokens().muted_foreground,
            Some(16.),
        );
        let button_rect = Rect::from_min_size(
            Pos2::new(form_x + form_width - button_width, y),
            Vec2::new(button_width, 30.),
        );
        if open.at(ui, button_rect, "open-workbuddy").clicked() {
            *action = WizardAction::WorkBuddyLogin;
        }
        y += 30. + 10.;

        if signed_in {
            let account_label = if en { "Account" } else { "账号" };
            let unavailable = if en { "N/A" } else { "不适用" };
            let nickname = account
                .map(|account| text_of(account, "nickname"))
                .unwrap_or_default();
            let nickname = if nickname.is_empty() {
                unavailable
            } else {
                nickname.as_str()
            };
            let domain = account
                .map(|account| text_of(account, "domain"))
                .unwrap_or_default();
            let line = format!("{account_label}: {nickname} · {domain}");
            paint_truncated_text(
                ui,
                Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(form_width, 19.)),
                &line,
                FontId::proportional(12.),
                ui.tokens().muted_foreground,
                Some(15.),
            );
            y += 19. + 10.;
            if let Some(credits) = workbuddy_credits_text(account, en) {
                let label = if en {
                    "Remaining credit"
                } else {
                    "剩余积分"
                };
                let line = format!("{label}: {credits}");
                paint_truncated_text(
                    ui,
                    Rect::from_min_size(Pos2::new(form_x, y), Vec2::new(form_width, 19.)),
                    &line,
                    FontId::proportional(12.),
                    ui.tokens().muted_foreground,
                    Some(15.),
                );
                y += 19. + 10.;
            }
        } else {
            let hint = if en {
                "Sign in to the WorkBuddy desktop app first."
            } else {
                "请先在 WorkBuddy 桌面应用中登录。"
            };
            y += draw_wrapped_hint(ui, form_x, y, form_width, hint) + 10.;
        }
        let association = if en {
            "Pick the models this provider should carry: finishing creates them with the provider."
        } else {
            "勾选要随这个供应商一起创建的模型：完成会把它们和供应商一起创建。"
        };
        y += draw_wrapped_hint(ui, form_x, y, form_width, association) + 10.;
        y - start
    }

    fn footer_buttons(&self, api: &Api, en: bool, busy: WizardBusyState) -> Vec<FooterButton> {
        let skipped = self.key_step_skipped(api);
        let processing = busy.is_processing();
        let sign_in_active = busy.is_sign_in_active();
        let mut buttons = vec![FooterButton {
            label: if en { "Close" } else { "关闭" },
            role: FooterRole::Navigation,
            enabled: busy.close_enabled(),
            busy: false,
            action: WizardAction::Close,
        }];
        if self.step != Step::Provider || sign_in_active {
            buttons.push(FooterButton {
                label: if en { "Back" } else { "返回" },
                role: FooterRole::Navigation,
                enabled: busy.back_enabled(),
                busy: false,
                action: WizardAction::Back,
            });
        }
        if self.step == Step::Model && self.finishing_provider() && self.generic_model_step() {
            buttons.push(FooterButton {
                label: if en {
                    "Finish without models"
                } else {
                    "不添加模型"
                },
                role: FooterRole::Alternative,
                enabled: busy.finish_enabled() && self.model_operation_target(),
                busy: processing,
                action: WizardAction::FinishWithoutModels,
            });
        }
        if self.step == Step::Keys
            && self.finishing_provider()
            && !self.is_official()
            && self.key_path == KeyPath::Login
            && !skipped
            && !self.relay_account_id.is_empty()
            && !sign_in_active
        {
            buttons.push(FooterButton {
                label: if en {
                    "Save provider only"
                } else {
                    "仅保存供应商"
                },
                role: FooterRole::Alternative,
                enabled: busy.finish_enabled(),
                busy: processing,
                action: WizardAction::FinishProviderOnly,
            });
        }
        let primary_hidden =
            sign_in_active || (self.step == Step::Keys && skipped && self.error.is_none());
        if !primary_hidden {
            buttons.push(FooterButton {
                label: if skipped {
                    if en {
                        "Save and Close"
                    } else {
                        "保存并关闭"
                    }
                } else if self.step == Step::Model {
                    if en { "Finish" } else { "完成" }
                } else if en {
                    "Next"
                } else {
                    "下一步"
                },
                role: FooterRole::Submit,
                enabled: busy.primary_enabled(
                    self.step == Step::Model
                        && self.generic_model_step()
                        && self.selected_model_count() == 0,
                ),
                busy: processing,
                action: if self.step == Step::Keys && skipped {
                    WizardAction::FinishProviderOnly
                } else {
                    WizardAction::Advance
                },
            });
        }
        buttons
    }

    fn draw_footer(
        &self,
        ui: &mut egui::Ui,
        rows: &[Vec<(&FooterButton, f32)>],
        default_enter: bool,
        escape: bool,
        action: &mut WizardAction,
    ) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0., ui.tokens().background);
        let inset = footer_inset(rect.width());
        let actions_height =
            FOOTER_HEIGHT + (rows.len().saturating_sub(1) as f32) * (kit::ANSWER_HEIGHT + 6.);
        let actions_left = |row: &[(&FooterButton, f32)]| {
            rect.right()
                - inset
                - row.iter().map(|(_, width)| width).sum::<f32>()
                - 6. * row.len().saturating_sub(1) as f32
        };
        if let Some(status) = self.error.as_deref().or(self.login_failure.as_deref()) {
            let status_rect = Rect::from_min_max(
                rect.min + Vec2::new(inset, 0.),
                if rect.height() > actions_height + 1. {
                    rect.max - Vec2::new(inset, actions_height)
                } else {
                    Pos2::new(actions_left(&rows[0]) - 6., rect.bottom())
                },
            );
            let format = egui::text::TextFormat {
                font_id: FontId::proportional(crate::UI_FONT_SIZE),
                color: ui.tokens().destructive,
                line_height: Some(16.),
                ..Default::default()
            };
            let mut job = egui::text::LayoutJob::single_section(status.to_owned(), format);
            job.wrap = egui::text::TextWrapping {
                max_width: status_rect.width().max(0.),
                max_rows: 2,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let galley = ui.painter().layout_job(job);
            ui.painter()
                .with_clip_rect(status_rect.intersect(ui.clip_rect()))
                .galley(
                    Pos2::new(
                        status_rect.left(),
                        status_rect.center().y - galley.size().y / 2.,
                    ),
                    galley,
                    ui.tokens().destructive,
                );
        }
        let mut y = rect.bottom() - actions_height + (FOOTER_HEIGHT - kit::ANSWER_HEIGHT) / 2.;
        for row in rows {
            let mut x = actions_left(row);
            for &(button, width) in row {
                let slot =
                    Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, kit::ANSWER_HEIGHT));
                let response =
                    button
                        .control()
                        .answer_at(ui, slot, ("wizard-footer", button.action));
                // Never override a body control or an explicit choice with the default.
                if response.clicked()
                    || (button.enabled
                        && ui.is_enabled()
                        && *action == WizardAction::None
                        && ((escape && button.action == WizardAction::Close)
                            || (default_enter && button.role == FooterRole::Submit)))
                {
                    *action = button.action;
                }
                x += width + 6.;
            }
            y += kit::ANSWER_HEIGHT + 6.;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum WizardAction {
    None,
    Close,
    Advance,
    Back,
    Refresh,
    RelayLogin,
    RelayRefresh,
    CancelRelaySignIn,
    WorkBuddyLogin,
    OfficialLogin,
    OfficialCancel,
    OfficialLogout,
    FinishWithoutModels,
    FinishProviderOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FooterRole {
    Navigation,
    Alternative,
    Submit,
}

struct FooterButton {
    label: &'static str,
    role: FooterRole,
    enabled: bool,
    busy: bool,
    action: WizardAction,
}

impl FooterButton {
    fn control(&self) -> Button<'static> {
        match self.role {
            FooterRole::Navigation => Button::secondary(self.label),
            FooterRole::Alternative => Button::secondary(self.label).busy(self.busy),
            FooterRole::Submit => Button::primary(self.label).busy(self.busy),
        }
        .enabled(self.enabled)
    }
}

fn footer_inset(width: f32) -> f32 {
    if width < 470. { 8. } else { 20. }
}

/// Wrap complete actions, not their labels. The last row stays right aligned.
fn footer_rows<'a>(
    ui: &egui::Ui,
    buttons: &'a [FooterButton],
    width: f32,
) -> Vec<Vec<(&'a FooterButton, f32)>> {
    let available = (width - 2. * footer_inset(width)).max(0.);
    let mut rows = vec![Vec::new()];
    let mut used = 0.;
    for button in buttons {
        let width = button.control().measured_width(ui).max(72.).min(available);
        if used > 0. && used + width > available {
            rows.push(Vec::new());
            used = 0.;
        }
        rows.last_mut().unwrap().push((button, width));
        used += width + 6.;
    }
    rows
}

fn required(en: bool) -> String {
    if en {
        "Fill in the required fields to continue."
    } else {
        "请填写必填项后继续。"
    }
    .into()
}

fn place<R>(ui: &mut egui::Ui, rect: Rect, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        add,
    )
    .inner
}

fn text_field_accessibility(
    response: &egui::Response,
    enabled: bool,
    value: &str,
    hint: &str,
    label: &str,
) {
    let value = value.to_owned();
    let hint = hint.to_owned();
    let label = label.to_owned();
    response.widget_info(move || {
        let mut info =
            egui::WidgetInfo::text_edit(enabled, value.clone(), value.clone(), hint.clone());
        info.label = Some(label.clone());
        info
    });
}

fn draw_label(ui: &mut egui::Ui, x: f32, y: f32, width: f32, label: &str, required: bool) {
    let rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, 16.));
    let font = crate::semibold_font(crate::UI_FONT_SIZE);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, ui.tokens().foreground);
    let text_w = galley.size().x;
    let pos = Pos2::new(rect.left(), rect.center().y - galley.size().y / 2.);
    ui.painter().galley(pos, galley, ui.tokens().foreground);
    if required {
        let star = ui.painter().layout_no_wrap(
            "＊".to_owned(),
            crate::semibold_font(crate::UI_FONT_SIZE),
            ui.tokens().destructive,
        );
        let gap = if label
            .chars()
            .last()
            .is_some_and(|character| character.is_ascii())
        {
            1.0
        } else {
            -1.0
        };
        ui.painter().galley(
            Pos2::new(
                rect.left() + text_w + gap,
                rect.center().y - star.size().y / 2.,
            ),
            star,
            ui.tokens().destructive,
        );
    }
}

fn draw_section_header(ui: &mut egui::Ui, x: f32, y: f32, width: f32, title: &str, subtitle: &str) {
    let rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, 24.));
    let title_galley = ui.painter().layout_no_wrap(
        title.to_owned(),
        crate::semibold_font(crate::UI_FONT_SIZE),
        ui.tokens().foreground,
    );
    let title_w = title_galley.size().x;
    ui.painter().galley(
        Pos2::new(
            rect.left() + 2.,
            rect.center().y - title_galley.size().y / 2.,
        ),
        title_galley,
        ui.tokens().foreground,
    );
    if !subtitle.is_empty() {
        let sub = ui.painter().layout_no_wrap(
            subtitle.to_owned(),
            FontId::proportional(12.),
            ui.tokens().muted_foreground,
        );
        ui.painter().galley(
            Pos2::new(
                rect.left() + 2. + title_w + 8.,
                rect.center().y - sub.size().y / 2.,
            ),
            sub,
            ui.tokens().muted_foreground,
        );
    }
}

fn draw_hint(ui: &mut egui::Ui, x: f32, y: f32, width: f32, text: &str) {
    let galley = ui.painter().layout(
        text.to_owned(),
        FontId::proportional(12.),
        ui.tokens().muted_foreground,
        width,
    );
    ui.painter()
        .galley(Pos2::new(x, y), galley, ui.tokens().muted_foreground);
}

fn draw_hint_in_rect(ui: &mut egui::Ui, rect: Rect, text: &str) {
    let galley = ui.painter().layout(
        text.to_owned(),
        FontId::proportional(12.),
        ui.tokens().muted_foreground,
        rect.width() - 32.,
    );
    let pos = Pos2::new(
        rect.center().x - galley.size().x / 2.,
        rect.center().y - galley.size().y / 2.,
    );
    ui.painter()
        .galley(pos, galley, ui.tokens().muted_foreground);
}

fn draw_picker(
    ui: &mut egui::Ui,
    rect: Rect,
    labels: &[String],
    selected: usize,
    enabled: bool,
    id_salt: &'static str,
) -> Option<usize> {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(rect, egui::Id::new((id_salt, "control")), sense);
    let rect = rect.expand2(Vec2::new(0., 3.));
    let tokens = ui.tokens();
    let fill = if enabled && response.hovered() {
        tokens.accent
    } else {
        tokens.background
    };
    let stroke = if response.has_focus() {
        Stroke::new(2_f32, tokens.ring)
    } else {
        Stroke::new(1_f32, tokens.input)
    };
    ui.painter()
        .rect(rect, 6., fill, stroke, egui::StrokeKind::Inside);
    let label = labels.get(selected).map(String::as_str).unwrap_or("");
    let color = if enabled {
        ui.tokens().foreground
    } else {
        ui.tokens().muted_foreground
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(13.), color);
    ui.painter().galley(
        Pos2::new(rect.left() + 10., rect.center().y - galley.size().y / 2.),
        galley,
        color,
    );
    super::picker_chevron(ui, rect.right_center() - Vec2::new(14., 0.));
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
            for (index, option) in labels.iter().enumerate() {
                if ui.selectable_label(index == selected, option).clicked() {
                    picked = Some(index);
                    ui.close();
                }
            }
        });
    picked
}

fn draw_segmented(
    ui: &mut egui::Ui,
    rect: Rect,
    labels: &[&str; 2],
    selected: usize,
    enabled: bool,
    id_salt: &'static str,
) -> Option<usize> {
    let mut active = selected;
    let area = Rect::from_center_size(rect.center(), Vec2::new(rect.width(), 32.));
    let mut tabs = ui.new_child(egui::UiBuilder::new().id_salt(id_salt).max_rect(area));
    tabs.add(
        shadcn_egui::components::tabs::Tabs::new(&mut active, labels)
            .width(rect.width())
            .enabled(enabled),
    );
    (active != selected).then_some(active)
}

fn operation_summary(value: &Value) -> Value {
    value
        .get("action_summary")
        .filter(|summary| summary.is_object())
        .cloned()
        .unwrap_or_else(|| value.clone())
}

fn relay_imported_slot_name(value: &Value) -> String {
    text_of(&operation_summary(value), "api_key_name")
}

fn relay_model_binding_payload(
    provider_id: &str,
    model_id: &str,
    station_id: &str,
    account_id: &str,
    resource_id: &str,
) -> Value {
    json!({
        "provider_id": provider_id,
        "model_id": model_id,
        "station_id": station_id,
        "account_id": account_id,
        "resource_id": resource_id,
    })
}

/// Follow the revision a successful dispatch returned so the next step in
/// this wizard speaks to the same draft the service just changed.
pub(super) fn sync_revision(api: &mut Api, value: &Value) {
    if let Some(revision) = value["revision"].as_u64()
        && let Some(snapshot) = std::sync::Arc::make_mut(&mut api.snapshot).as_object_mut()
    {
        snapshot.insert("revision".into(), json!(revision));
    }
}

fn provider_add_payload(
    name: &str,
    endpoint: &str,
    key_name: &str,
    pending_token: &str,
    reuse_same_provider: bool,
) -> Value {
    let mut payload = json!({
        "provider": {
            "name": name,
            "api_base": endpoint,
            "auth_kind": "api_key",
            "enabled": true,
            "models": [],
            "create_default_api_key": true,
            "initial_api_key_name": key_name,
        },
        "pending_api_key": pending_token,
    });
    if reuse_same_provider {
        payload["reuse_same_provider"] = json!(true);
    }
    payload
}

fn new_pending_key_identity() -> (String, String) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or_default();
    (
        format!("wizard-{now:x}-{sequence:x}"),
        format!("staged-{sequence:x}"),
    )
}

fn text_of(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

fn station_self_grouped_settings(
    key_path: KeyPath,
    official: bool,
    account: Option<&Value>,
) -> bool {
    key_path == KeyPath::Login
        && !official
        && account.is_some_and(|account| {
            account["auto_grouping"] == true && account["password_saved"] == true
        })
}

fn snapshot_providers(api: &Api) -> Vec<Value> {
    api.snapshot["domains"]["providers_models"]["providers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn relay_account_rows(api: &Api) -> Vec<Value> {
    let domain = &api.snapshot["domains"]["relay_accounts"];
    let domain = if domain["state"]
        .as_object()
        .is_some_and(|state| !state.is_empty())
    {
        &domain["state"]
    } else {
        domain
    };
    domain["accounts"].as_array().cloned().unwrap_or_default()
}

fn relay_stations(api: &Api) -> Vec<Value> {
    let domain = &api.snapshot["domains"]["relay_accounts"];
    let domain = if domain["state"]
        .as_object()
        .is_some_and(|state| !state.is_empty())
    {
        &domain["state"]
    } else {
        domain
    };
    domain["stations"].as_array().cloned().unwrap_or_default()
}

fn relay_station_at_endpoint(api: &Api, endpoint: &str) -> Option<Value> {
    let target = station_origin_key(endpoint);
    if target.is_empty() {
        return None;
    }
    relay_stations(api).into_iter().find(|station| {
        let origin = text_of(station, "origin");
        let origin = if origin.trim().is_empty() {
            text_of(station, "base_url")
        } else {
            origin
        };
        station_origin_key(&origin) == target
    })
}

fn station_origin_key(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut normalized = with_url_scheme(trimmed);
    while normalized.ends_with('/') {
        normalized.pop();
    }
    loop {
        let lower = normalized.to_ascii_lowercase();
        let Some(suffix) = ["/login", "/signin", "/sign-in", "/dashboard", "/v1"]
            .iter()
            .find(|suffix| lower.ends_with(**suffix))
        else {
            break;
        };
        let new_len = normalized.len() - suffix.len();
        normalized.truncate(new_len);
        while normalized.ends_with('/') {
            normalized.pop();
        }
    }
    let Some((scheme, rest)) = normalized.split_once("://") else {
        return normalized.to_ascii_lowercase();
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{}", path.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    let scheme = scheme.to_ascii_lowercase();
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (host_port, None),
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let default_port =
        (scheme == "https" && port == Some("443")) || (scheme == "http" && port == Some("80"));
    let port_part = match port {
        Some(port) if !default_port => format!(":{port}"),
        _ => String::new(),
    };
    format!("{scheme}://{host}{port_part}{path}")
}

fn signed_in_accounts_for_origin(accounts: &[Value], endpoint: &str) -> Vec<Value> {
    let origin = with_url_scheme(endpoint.trim())
        .trim_end_matches('/')
        .to_ascii_lowercase();
    accounts
        .iter()
        .filter(|account| {
            text_of(account, "origin")
                .trim_end_matches('/')
                .to_ascii_lowercase()
                == origin
                && relay_account_usable(account)
        })
        .cloned()
        .collect()
}

fn relay_account_usable(account: &Value) -> bool {
    if text_of(account, "resource_error") == "login_expired" {
        return false;
    }
    text_of(account, "login_status") == "signed_in"
        || text_of(account, "resource_status") == "ready"
        || account["resources"]
            .as_array()
            .is_some_and(|resources| !resources.is_empty())
}

fn relay_account_display_name(account: &Value) -> String {
    let username = text_of(account, "username");
    if !username.trim().is_empty() {
        return username.trim().to_owned();
    }
    let label = text_of(account, "label");
    if !label.trim().is_empty() {
        return label.trim().to_owned();
    }
    text_of(account, "id")
}

fn relay_group_multiplier(account: &Value, resource: &Value) -> Option<f64> {
    let group_id = text_of(resource, "group_id");
    if group_id.trim().is_empty() {
        return None;
    }
    account["groups"]
        .as_array()?
        .iter()
        .find(|group| text_of(group, "id") == group_id)?["multiplier"]
        .as_f64()
        .filter(|multiplier| multiplier.is_finite())
}

fn relay_resource_choice_label(account: &Value, resource: &Value, en: bool) -> String {
    let api_name = text_of(resource, "api_name");
    let name = text_of(resource, "name");
    let id = text_of(resource, "id");
    let mut label = if !api_name.trim().is_empty() {
        api_name
    } else if !name.trim().is_empty() {
        name
    } else {
        id
    };
    if let Some(multiplier) = relay_group_multiplier(account, resource) {
        label.push_str(&format!(" (×{multiplier})"));
    }
    let group_id = text_of(resource, "group_id");
    let group_name = text_of(resource, "group_name");
    if group_id.trim().is_empty() && group_name.trim().is_empty() {
        label.push_str(if en {
            " (no group)"
        } else {
            "（未分配分组）"
        });
    }
    label
}

fn empty_relay_keys_hint(account: Option<&Value>, en: bool) -> String {
    let Some(account) = account else {
        return if en {
            "No signed-in account yet. After signing in, the keys this station provides appear here."
        } else {
            "还没有已登录账号。登录后，这里会列出该站点提供的密钥。"
        }
        .into();
    };
    match text_of(account, "resource_error").as_str() {
        "login_expired" => {
            return if en {
                "The sign-in has expired. Sign in again."
            } else {
                "登录已失效，请重新登录。"
            }
            .into();
        }
        _ => {}
    }
    if !relay_account_usable(account) {
        return if en {
            "No signed-in account yet. After signing in, the keys this station provides appear here."
        } else {
            "还没有已登录账号。登录后，这里会列出该站点提供的密钥。"
        }
        .into();
    }
    match text_of(account, "resource_error").as_str() {
        "unavailable" => if en {
            "API resources could not be loaded. Select Refresh Resources; if the problem continues, sign in again."
        } else {
            "无法加载 API 资源。请点击“刷新”；若问题持续，请重新登录。"
        }
        .into(),
        "no_models" => if en {
            "The station's keys have no available models yet."
        } else {
            "该站点的密钥还没有可用模型。"
        }
        .into(),
        _ => {
            if text_of(account, "resource_status") == "idle" {
                if en {
                    "API resources have not been loaded. Select Refresh Resources."
                } else {
                    "尚未加载 API 资源。请点击“刷新”。"
                }
            } else if en {
                "This station has no API keys available yet."
            } else {
                "该站点还没有可用的 API 密钥。"
            }
            .into()
        }
    }
}

fn enabled_relay_resources(account: Option<&Value>) -> Vec<Value> {
    account
        .and_then(|account| account["resources"].as_array())
        .into_iter()
        .flatten()
        .filter(|resource| resource["enabled"] != false && resource["pending_delete"] != true)
        .cloned()
        .collect()
}

fn provider_kind_of(provider: &Value) -> Kind {
    let channel = super::text(&provider["channel"]);
    if matches!(channel, "kilo")
        && matches!(
            super::text(&provider["auth_kind"]),
            "our_free_model_login" | "our_free_model" | "our_free_model_kilo" | "kilo_login"
        )
    {
        return Kind::OurFreeModelKilo;
    }
    match super::text(&provider["auth_kind"]) {
        "openai_login" => Kind::OpenAi,
        "workbuddy_login" | "workbuddy" => Kind::WorkBuddy,
        "workbuddy_global_login" | "workbuddy-global" => Kind::WorkBuddyGlobal,
        "our_free_model_login" | "our_free_model" => Kind::OurFreeModel,
        "our_free_model_kilo" => Kind::OurFreeModelKilo,
        _ => Kind::Api,
    }
}

fn provider_options(api: &Api, kind: Kind) -> Vec<(String, String)> {
    snapshot_providers(api)
        .into_iter()
        .filter(|provider| {
            let actual = provider_kind_of(provider);
            if kind == Kind::Api {
                matches!(actual, Kind::Api)
            } else {
                actual == kind
            }
        })
        .filter_map(|provider| {
            let id = super::text(&provider["id"]).to_owned();
            let display = super::text(&provider["display_name"]);
            let label = if display.is_empty() {
                id.clone()
            } else {
                display.to_owned()
            };
            (!id.is_empty()).then_some((id, label))
        })
        .collect()
}

fn key_options(api: &Api, provider_id: &str, existing: bool) -> Vec<(String, String)> {
    let mut options = vec![(
        String::new(),
        if api.english() {
            "Add new API key".to_owned()
        } else {
            "添加新的 API 密钥".to_owned()
        },
    )];
    if !existing || provider_id.is_empty() {
        return options;
    }
    if let Some(provider) = snapshot_providers(api)
        .into_iter()
        .find(|provider| super::text(&provider["id"]) == provider_id)
    {
        for key in provider["key_states"].as_array().into_iter().flatten() {
            let id = text_of(key, "id");
            let name = text_of(key, "name");
            if id.is_empty() || name.is_empty() {
                continue;
            }
            let configured = key["configured"] == true;
            let suffix = if configured {
                if api.english() { "" } else { "（已配置）" }
            } else if api.english() {
                " (not set)"
            } else {
                "（未设置）"
            };
            options.push((id, format!("{name}{suffix}")));
        }
    }
    options
}

fn unique_service_name(api: &Api, base: &str) -> String {
    let mut names = BTreeSet::new();
    for provider in snapshot_providers(api) {
        let display = super::text(&provider["display_name"]);
        let id = super::text(&provider["id"]);
        let value = if display.is_empty() { id } else { display };
        if !value.trim().is_empty() {
            names.insert(value.trim().to_lowercase());
        }
    }
    if !names.contains(&base.to_lowercase()) {
        return base.to_owned();
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{base} {suffix}");
        if !names.contains(&candidate.to_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn suggest_key_name(api: &Api) -> String {
    const WORDS: [&str; 24] = [
        "coral", "maple", "cedar", "orbit", "nova", "pixel", "delta", "ember", "falcon", "grove",
        "harbor", "ivy", "jade", "lumen", "meadow", "nimbus", "oasis", "pebble", "quartz", "raven",
        "sable", "tide", "umber", "willow",
    ];
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as usize)
        .unwrap_or_default();
    let mut existing = BTreeSet::new();
    for provider in snapshot_providers(api) {
        for key in provider["key_states"].as_array().into_iter().flatten() {
            let name = text_of(key, "name");
            if !name.is_empty() {
                existing.insert(name);
            }
        }
    }
    let base = WORDS[seed % WORDS.len()];
    if !existing.contains(base) {
        return base.to_owned();
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn workbuddy_status_payload(refresh: bool) -> Value {
    json!({"refresh": refresh})
}

fn workbuddy_login_payload(provider: &str) -> Value {
    json!({"provider": provider})
}

fn workbuddy_account_from_status(summary: &Value, provider: &str) -> Value {
    summary["providers"]
        .get(provider)
        .filter(|account| account.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn workbuddy_credits_text(account: Option<&Value>, en: bool) -> Option<String> {
    let credits = account?.get("credits")?;
    if credits["unlimited"] == true {
        return Some(if en { "Unlimited" } else { "不限" }.to_owned());
    }
    let total = credits["total"]
        .as_f64()
        .filter(|value| value.is_finite())?;
    let whole = (total + 0.5).floor();
    if whole == 0. && total > 0. {
        return Some(if total < 0.1 {
            format!("{total:.2}")
        } else {
            format!("{total:.1}")
        });
    }
    Some(if whole == 0. {
        "0".to_owned()
    } else {
        format!("{whole:.0}")
    })
}

fn relay_origin_display(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut normalized = with_url_scheme(trimmed);
    while normalized.ends_with('/') {
        normalized.pop();
    }
    loop {
        let lower = normalized.to_ascii_lowercase();
        let Some(suffix) = ["/login", "/signin", "/sign-in", "/dashboard", "/v1"]
            .iter()
            .find(|suffix| lower.ends_with(**suffix))
        else {
            break;
        };
        normalized.truncate(normalized.len() - suffix.len());
    }
    normalized
}

fn layout_hint(ui: &egui::Ui, text: &str, width: f32) -> std::sync::Arc<egui::text::Galley> {
    let format = egui::text::TextFormat {
        font_id: FontId::proportional(12.),
        color: ui.tokens().muted_foreground,
        line_height: Some(15.),
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::single_section(text.to_owned(), format);
    job.wrap = egui::text::TextWrapping::wrap_at_width(width.max(0.));
    ui.painter().layout_job(job)
}

fn draw_wrapped_hint(ui: &mut egui::Ui, x: f32, y: f32, width: f32, text: &str) -> f32 {
    let galley = layout_hint(ui, text, width);
    let height = galley.size().y + 4.;
    ui.painter()
        .galley(Pos2::new(x, y + 2.), galley, ui.tokens().muted_foreground);
    height
}

fn paint_truncated_text(
    ui: &egui::Ui,
    rect: Rect,
    text: &str,
    font: FontId,
    color: Color32,
    line_height: Option<f32>,
) {
    let format = egui::text::TextFormat {
        font_id: font,
        color,
        line_height,
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::single_section(text.to_owned(), format);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.));
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        Pos2::new(rect.left(), rect.center().y - galley.size().y / 2.),
        galley,
        color,
    );
}

fn with_url_scheme(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.starts_with("os.environ/") {
        return trimmed.to_owned();
    }
    if let Some((scheme, _)) = trimmed.split_once("://")
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'))
    {
        return trimmed.to_owned();
    }
    format!("https://{}", trimmed.trim_start_matches('/'))
}

fn suggested_provider_name(value: &str) -> String {
    let normalized = with_url_scheme(value);
    let without_scheme = normalized
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(&normalized);
    let authority = without_scheme.split('/').next().unwrap_or_default();
    let host = authority
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_lowercase();
    if !host.contains('.') || host.starts_with('.') {
        return String::new();
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return String::new();
    }
    let labels: Vec<&str> = host.split('.').filter(|part| !part.is_empty()).collect();
    if labels.len() < 2 {
        return String::new();
    }
    let suggestion = labels[labels.len().saturating_sub(2)];
    if suggestion.len() > 1 {
        suggestion.to_owned()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_origin_key_normalizes_scheme_port_case_and_suffixes() {
        assert_eq!(
            station_origin_key("127.0.0.1:43319/login/"),
            "https://127.0.0.1:43319"
        );
        assert_eq!(
            station_origin_key("HTTPS://WWW.Example.COM:443/v1/"),
            "https://example.com"
        );
        assert_eq!(
            station_origin_key("http://Example.com:80/dashboard"),
            "http://example.com"
        );
        assert_eq!(
            station_origin_key("https://relay.test:8443/prefix/"),
            "https://relay.test:8443/prefix"
        );
        assert_eq!(station_origin_key("  "), "");
    }

    #[test]
    fn relay_station_at_endpoint_matches_station_origin() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        api.snapshot = json!({
            "domains": {"relay_accounts": {"stations": [{
                "id": "station-a", "name": "Fixture", "origin": "http://127.0.0.1:43319"
            }]}}
        })
        .into();
        assert_eq!(
            text_of(
                &relay_station_at_endpoint(&api, "http://127.0.0.1:43319/v1/").unwrap(),
                "id"
            ),
            "station-a"
        );
        assert!(relay_station_at_endpoint(&api, "https://other.test").is_none());
    }

    #[test]
    fn relay_resource_choice_label_carries_group_multiplier_and_ungrouped_warning() {
        let account = json!({
            "groups":[{"id":"g1","name":"default","multiplier":1.5}]
        });
        let grouped = json!({"id":"r1","name":"Primary","group_id":"g1"});
        assert_eq!(
            relay_resource_choice_label(&account, &grouped, false),
            "Primary (×1.5)"
        );
        let ungrouped = json!({"id":"r2","api_name":"API","group_id":""});
        assert_eq!(
            relay_resource_choice_label(&account, &ungrouped, true),
            "API (no group)"
        );
        assert_eq!(
            relay_resource_choice_label(&account, &ungrouped, false),
            "API（未分配分组）"
        );
    }

    #[test]
    fn relay_account_usable_accepts_an_observed_session_and_refuses_expired_logins() {
        assert!(relay_account_usable(&json!({"login_status":"signed_in"})));
        assert!(relay_account_usable(&json!({
            "login_status":"signed_out","resource_status":"ready"
        })));
        assert!(relay_account_usable(&json!({
            "login_status":"signed_out","resources":[{"id":"r1"}]
        })));
        assert!(!relay_account_usable(&json!({
            "login_status":"signed_in",
            "resource_status":"ready",
            "resource_error":"login_expired",
            "resources":[{"id":"r1"}]
        })));
        assert!(!relay_account_usable(&json!({"login_status":"signed_out"})));
    }

    #[test]
    fn empty_relay_keys_hint_names_the_reason_the_list_is_empty() {
        assert!(empty_relay_keys_hint(None, false).contains("还没有已登录账号"));
        assert!(
            empty_relay_keys_hint(
                Some(&json!({"login_status":"signed_in","resource_status":"idle"})),
                false
            )
            .contains("尚未加载 API 资源")
        );
        assert!(
            empty_relay_keys_hint(
                Some(&json!({"login_status":"signed_in","resource_error":"no_models"})),
                true
            )
            .contains("no available models")
        );
        assert!(
            empty_relay_keys_hint(
                Some(&json!({"login_status":"signed_in","resource_status":"ready"})),
                true
            )
            .contains("no API keys available")
        );
    }

    #[test]
    fn official_auth_summary_sets_status_challenge_and_poll_schedule() {
        let mut wizard = Wizard {
            kind: Kind::OpenAi,
            key_path: KeyPath::Login,
            ..Wizard::default()
        };
        wizard.apply_official_auth(&json!({"action_summary":{
            "auth_status":"authorizing",
            "account_ref":"account-1",
            "verification_uri":"https://auth.openai.com/device",
            "user_code":"ABCD-1234"
        }}));
        assert_eq!(wizard.official_status, "authorizing");
        assert_eq!(wizard.official_account_ref, "account-1");
        assert_eq!(
            wizard.official_verification_uri,
            "https://auth.openai.com/device"
        );
        assert_eq!(wizard.official_user_code, "ABCD-1234");
        assert!(wizard.official_poll_next.is_some());
        wizard.apply_official_auth(&json!({"auth_status":"signed_in"}));
        assert_eq!(wizard.official_status, "signed_in");
        assert!(wizard.official_poll_next.is_none());
    }

    #[test]
    fn cancelling_keeps_the_account_selection_while_logout_forgets_it() {
        let mut wizard = Wizard {
            kind: Kind::OpenAi,
            key_path: KeyPath::Login,
            official_status: "authorizing".into(),
            official_account_ref: "account-1".into(),
            official_verification_uri: "https://auth.openai.com/codex/device".into(),
            official_user_code: "ABCD-1234".into(),
            official_poll_next: Some(web_time::Instant::now()),
            ..Wizard::default()
        };

        wizard.apply_official_auth_control(false, &json!({"auth_status":"signed_out"}));
        assert_eq!(wizard.official_status, "signed_out");
        assert_eq!(wizard.official_account_ref, "account-1");
        assert!(wizard.official_verification_uri.is_empty());
        assert!(wizard.official_user_code.is_empty());
        assert!(wizard.official_poll_next.is_none());

        wizard.official_account_ref = "account-1".into();
        wizard.apply_official_auth_control(true, &json!({"auth_status":"signed_out"}));
        assert_eq!(wizard.official_status, "signed_out");
        assert!(wizard.official_account_ref.is_empty());
    }

    #[test]
    fn official_login_cannot_continue_until_the_account_is_signed_in() {
        let mut wizard = Wizard {
            kind: Kind::OpenAi,
            key_path: KeyPath::Login,
            ..Wizard::default()
        };
        assert!(wizard.keys_step_ready(false).is_err());
        wizard.official_status = "authorizing".into();
        assert!(wizard.keys_step_ready(false).is_err());
        wizard.official_status = "signed_in".into();
        assert!(wizard.keys_step_ready(false).is_ok());
    }

    #[test]
    fn pending_secret_target_matches_the_core_wizard_contract() {
        let wizard = Wizard {
            pending_key_token: "wizard-test".into(),
            pending_key_name: "staged-name".into(),
            ..Wizard::default()
        };
        assert_eq!(
            wizard.pending_secret_target(),
            "__wizard_provider__wizard-test\u{1f}staged-name"
        );
    }

    #[test]
    fn each_wizard_gets_a_fresh_pending_key_identity() {
        let first = new_pending_key_identity();
        let second = new_pending_key_identity();
        assert_ne!(first.0, second.0);
        assert_ne!(first.1, second.1);
    }

    #[test]
    fn a_fallback_key_name_finishes_the_wizard() {
        let wizard = Wizard {
            key_name: "  ".into(),
            pending_key_name: "staged-name".into(),
            ..Wizard::default()
        };
        assert_eq!(wizard.final_key_name(), "staged-name");
    }

    #[test]
    fn finish_creates_the_provider_and_adopts_its_staged_key_once() {
        let payload = provider_add_payload(
            "Example",
            "https://example.test/v1",
            "quartz",
            "wizard-7",
            true,
        );
        assert_eq!(payload["pending_api_key"], "wizard-7");
        assert_eq!(payload["reuse_same_provider"], true);
        assert_eq!(payload["provider"]["name"], "Example");
        assert_eq!(payload["provider"]["api_base"], "https://example.test/v1");
        assert_eq!(payload["provider"]["auth_kind"], "api_key");
        assert_eq!(payload["provider"]["create_default_api_key"], true);
        assert_eq!(payload["provider"]["initial_api_key_name"], "quartz");
        assert_eq!(payload["provider"]["models"], json!([]));
    }

    #[test]
    fn relay_key_step_lists_only_signed_in_accounts_at_the_selected_origin() {
        let accounts = vec![
            json!({"id":"usable","origin":"https://relay.example/","login_status":"signed_in"}),
            json!({"id":"signed-out","origin":"https://relay.example","login_status":"signed_out"}),
            json!({"id":"other","origin":"https://other.example","login_status":"signed_in"}),
        ];
        let usable = signed_in_accounts_for_origin(&accounts, "relay.example");
        assert_eq!(usable.len(), 1);
        assert_eq!(usable[0]["id"], "usable");
    }

    #[test]
    fn relay_key_step_lists_only_enabled_keys_owned_by_the_selected_account() {
        let selected = json!({"resources":[
            {"id":"enabled","enabled":true},
            {"id":"implicitly-enabled"},
            {"id":"disabled","enabled":false},
            {"id":"pending-delete","enabled":true,"pending_delete":true}
        ]});
        let sibling = json!({"resources":[{"id":"sibling-only","enabled":true}]});
        let resources = enabled_relay_resources(Some(&selected));
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0]["id"], "enabled");
        assert_eq!(resources[1]["id"], "implicitly-enabled");
        assert!(
            enabled_relay_resources(Some(&sibling))
                .iter()
                .all(|resource| resource["id"] != "enabled")
        );
        assert!(enabled_relay_resources(None).is_empty());
    }

    #[test]
    fn imported_relay_model_names_the_slot_returned_by_the_import() {
        let imported = json!({"revision":2,"action_summary":{
            "operation":"provider_relay_key_import",
            "slot_id":"slot-generated",
            "api_key_name":"Alpha key-2"
        }});
        let mut wizard = Wizard {
            models: vec![ModelChoice {
                id: "model-alpha".into(),
                label: "model-alpha".into(),
                capabilities: Value::Null,
            }],
            selected_models: ["model-alpha".into()].into_iter().collect(),
            ..Wizard::default()
        };
        wizard.effective_key_name = relay_imported_slot_name(&imported);
        let rows = wizard.model_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["api_key_name"], "Alpha key-2");
        assert_eq!(rows[0]["name"], "model-alpha");
    }

    #[test]
    fn relay_model_is_bound_after_creation_to_the_selected_account_resource() {
        let wizard = Wizard {
            kind: Kind::Api,
            key_path: KeyPath::Login,
            provider_id: "Fixture Relay".into(),
            relay_account_id: "account-a".into(),
            relay_resource_id: "resource-b".into(),
            effective_key_name: "Imported key".into(),
            models: vec![ModelChoice {
                id: "model-b".into(),
                label: "model-b".into(),
                capabilities: Value::Null,
            }],
            selected_models: ["model-b".into()].into_iter().collect(),
            ..Wizard::default()
        };
        let rows = wizard.model_rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].get("api_key_name").is_none());
        assert_eq!(
            relay_model_binding_payload(
                "Fixture Relay",
                "model-b",
                "station-1",
                "account-a",
                "resource-b"
            ),
            json!({
                "provider_id":"Fixture Relay",
                "model_id":"model-b",
                "station_id":"station-1",
                "account_id":"account-a",
                "resource_id":"resource-b"
            })
        );
    }

    #[test]
    fn fetched_model_capabilities_travel_with_the_selected_import_row() {
        let mut wizard = Wizard {
            kind: Kind::Api,
            fetch_state: FetchState::Loading,
            ..Wizard::default()
        };
        wizard.apply_fetch(&json!({"action_summary":{
            "available":true,
            "models":["gpt-persistent"],
            "model_capabilities":{
                "gpt-persistent":{
                    "supports_codex_persistent_mode":true,
                    "codex_persistent_turn_budget":{"budget_seconds":900},
                    "supports_responses_web_search":true,
                    "ignored":"value"
                }
            }
        }}));
        wizard.selected_models.insert("gpt-persistent".into());
        let rows = wizard.model_rows();
        assert_eq!(rows[0]["supports_codex_persistent_mode"], true);
        assert_eq!(
            rows[0]["codex_persistent_turn_budget"]["budget_seconds"],
            900
        );
        assert_eq!(rows[0]["supports_responses_web_search"], true);
        assert!(rows[0].get("ignored").is_none());
    }

    #[test]
    fn existing_provider_selection_is_valid_before_provider_id_is_copied_on_advance() {
        let wizard = Wizard {
            mode: Mode::Existing,
            provider_selection: "Flow Relay".into(),
            provider_id: String::new(),
            ..Wizard::default()
        };
        assert!(wizard.has_existing_provider_selection());
        let empty = Wizard {
            mode: Mode::Existing,
            provider_selection: "  ".into(),
            ..Wizard::default()
        };
        assert!(!empty.has_existing_provider_selection());
    }

    #[test]
    fn account_confirmation_skips_keys_only_for_a_self_grouped_saved_account() {
        let account = json!({"auto_grouping": true, "password_saved": true});
        assert!(station_self_grouped_settings(
            KeyPath::Login,
            false,
            Some(&account)
        ));
        assert!(!station_self_grouped_settings(
            KeyPath::Manual,
            false,
            Some(&account)
        ));
        assert!(!station_self_grouped_settings(
            KeyPath::Login,
            true,
            Some(&account)
        ));
        let manual = json!({"auto_grouping": false, "password_saved": true});
        assert!(!station_self_grouped_settings(
            KeyPath::Login,
            false,
            Some(&manual)
        ));
        let unsaved = json!({"auto_grouping": true, "password_saved": false});
        assert!(!station_self_grouped_settings(
            KeyPath::Login,
            false,
            Some(&unsaved)
        ));
        assert!(!station_self_grouped_settings(KeyPath::Login, false, None));
    }

    #[test]
    fn skipped_keys_step_drops_the_model_rail_entry_and_renames_the_step() {
        let wizard = Wizard {
            kind: Kind::Api,
            ..Wizard::default()
        };
        assert_eq!(wizard.steps(false, false), vec!["供应商", "密钥", "模型"]);
        assert_eq!(wizard.steps(false, true), vec!["供应商", "账号确认"]);
        assert_eq!(wizard.window_height(true), 460.);
        let skipped_wizard = Wizard {
            step: Step::Keys,
            ..wizard
        };
        assert_eq!(skipped_wizard.window_height(true), 300.);
    }

    #[test]
    fn account_confirmation_starts_the_auto_save_while_no_job_is_pending() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        api.snapshot = json!({
            "revision": 1,
            "core_instance_id": "wizard-test",
            "domains": {"relay_accounts": {"accounts": [{
                "id": "account-a",
                "station_id": "station-a",
                "origin": "http://127.0.0.1:43319",
                "login_status": "signed_in",
                "auto_grouping": true,
                "password_saved": true,
                "resources": []
            }]}}
        })
        .into();
        let mut wizard = Wizard {
            open: true,
            kind: Kind::Api,
            key_path: KeyPath::Login,
            step: Step::Keys,
            endpoint: "http://127.0.0.1:43319".into(),
            name: "Flow Wizard".into(),
            relay_account_id: "account-a".into(),
            ..Wizard::default()
        };
        assert!(wizard.pending.is_none());
        wizard.poll(&mut api);
        let (_, job) = wizard.pending.as_ref().expect("the auto-save started");
        assert!(matches!(
            job,
            Job::CreateRelayProvider {
                add_models: false,
                import_key: false
            }
        ));
        assert_eq!(wizard.auto_saved_account, "account-a");
    }

    #[test]
    fn generic_model_step_and_finishing_provider_gate_the_footer_actions() {
        let api = Wizard {
            kind: Kind::Api,
            ..Wizard::default()
        };
        assert!(api.generic_model_step());
        assert!(api.finishing_provider());
        let existing = Wizard {
            kind: Kind::Api,
            mode: Mode::Existing,
            provider_selection: "Flow Relay".into(),
            provider_id: "Flow Relay".into(),
            ..Wizard::default()
        };
        assert!(existing.finishing_provider());
        let unfinished = Wizard {
            mode: Mode::Existing,
            provider_selection: "Flow Relay".into(),
            ..Wizard::default()
        };
        assert!(!unfinished.finishing_provider());
        let service = Wizard {
            kind: Kind::WorkBuddy,
            ..Wizard::default()
        };
        assert!(!service.generic_model_step());
        let official = Wizard {
            kind: Kind::OpenAi,
            key_path: KeyPath::Login,
            ..Wizard::default()
        };
        assert!(!official.generic_model_step());
    }

    #[test]
    fn wizard_jobs_map_to_independent_processing_login_and_resource_states() {
        let processing = [
            Job::CreateKey {
                key_name: "key".into(),
            },
            Job::Capability {
                key_name: "key".into(),
            },
            Job::StageSecret {
                key_name: "key".into(),
            },
            Job::CreateProviderForFinish { add_models: true },
            Job::CreateServiceProviderForFinish { add_models: false },
            Job::AddModels,
            Job::CreateRelayProvider {
                add_models: true,
                import_key: true,
            },
            Job::BindRelayStation {
                add_models: false,
                import_key: false,
            },
            Job::ImportRelayKey { add_models: true },
            Job::SelectRelayModels {
                model_ids: vec!["model".into()],
                next: 1,
            },
            Job::CreateOfficialProvider,
        ];
        for job in processing {
            let state = WizardBusyState::from_parts(Some(&job), false, false, false);
            assert!(state.is_processing(), "{job:?}");
            assert!(!state.is_login_busy(), "{job:?}");
            assert!(!state.is_resources_busy(), "{job:?}");
            assert!(state.is_wizard_busy(), "{job:?}");
            assert!(!state.close_enabled(), "{job:?}");
            assert!(!state.back_enabled(), "{job:?}");
            assert!(state.finish_enabled(), "{job:?}");
            assert!(!state.primary_enabled(true), "{job:?}");
            assert!(!state.can_start_action(), "{job:?}");
            assert!(!state.can_start_back(), "{job:?}");
        }

        let detect = Job::DetectRelayType;
        let login = WizardBusyState::from_parts(Some(&detect), false, false, false);
        assert!(login.is_login_busy());
        assert!(!login.is_sign_in_active());
        assert!(!login.is_processing());
        assert!(!login.is_resources_busy());
        assert!(login.close_enabled());
        assert!(login.back_enabled());
        assert!(!login.finish_enabled());
        assert!(!login.primary_enabled(false));
        assert!(login.relay_action_enabled(true, true));
        assert!(!login.relay_action_enabled(false, true));
        assert!(!login.can_start_action());
        assert!(login.can_start_back());

        let relay_login = WizardBusyState::from_parts(None, false, true, false);
        assert!(relay_login.is_login_busy());
        assert!(relay_login.is_sign_in_active());
        assert!(!relay_login.is_processing());
        assert!(relay_login.close_enabled());
        assert!(relay_login.back_enabled());
        assert!(!relay_login.finish_enabled());

        let refresh = Job::RefreshRelayResources;
        let resources = WizardBusyState::from_parts(Some(&refresh), false, false, false);
        assert!(resources.is_resources_busy());
        assert!(!resources.is_processing());
        assert!(!resources.is_login_busy());
        assert!(resources.close_enabled());
        assert!(resources.back_enabled());
        assert!(!resources.finish_enabled());
        assert!(!resources.primary_enabled(false));
        assert!(resources.relay_action_enabled(true, true));
        assert!(!resources.relay_action_enabled(false, true));

        let background = [
            Job::FetchModels,
            Job::OfficialAuthStart,
            Job::OfficialAuthStatus,
            Job::OfficialAuthCancel,
            Job::OfficialAuthLogout,
        ];
        for job in background {
            let state = WizardBusyState::from_parts(Some(&job), false, false, false);
            assert!(!state.is_wizard_busy(), "{job:?}");
            assert!(state.close_enabled(), "{job:?}");
            assert!(state.back_enabled(), "{job:?}");
            assert!(state.finish_enabled(), "{job:?}");
            assert!(state.primary_enabled(false), "{job:?}");
            assert!(state.can_start_action(), "{job:?}");
            assert!(state.can_start_back(), "{job:?}");
        }

        let discard = WizardBusyState::from_parts(None, true, false, false);
        assert!(discard.is_global_busy());
        assert!(discard.close_enabled());
        assert!(!discard.back_enabled());
        assert!(!discard.finish_enabled());
        assert!(!discard.primary_enabled(false));
        assert!(!discard.can_start_action());

        let api_busy = WizardBusyState::from_parts(None, false, false, true);
        assert_eq!(api_busy, discard);
    }

    #[test]
    fn wizard_busy_state_reads_api_and_discard_lifecycles() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        api.loading = false;
        let mut wizard = Wizard::default();
        assert!(!WizardBusyState::from_wizard(&wizard, &api).is_wizard_busy());

        api.loading = true;
        assert!(WizardBusyState::from_wizard(&wizard, &api).is_global_busy());
        api.snapshot = json!({"revision":7}).into();
        assert!(WizardBusyState::from_wizard(&wizard, &api).can_start_action());
        api.loading = false;
        api.busy = true;
        assert!(WizardBusyState::from_wizard(&wizard, &api).is_global_busy());
        api.busy = false;
        api.committing = true;
        assert!(WizardBusyState::from_wizard(&wizard, &api).is_global_busy());
        api.committing = false;

        wizard.discard_requests.push(7);
        assert!(WizardBusyState::from_wizard(&wizard, &api).is_global_busy());
        wizard.discard_requests.clear();
        wizard.pending = Some((8, Job::DetectRelayType));
        let login = WizardBusyState::from_wizard(&wizard, &api);
        assert!(login.is_login_busy());
        assert!(!login.is_processing());
        wizard.pending = Some((9, Job::RefreshRelayResources));
        let resources = WizardBusyState::from_wizard(&wizard, &api);
        assert!(resources.is_resources_busy());
        assert!(!resources.is_login_busy());
    }

    #[test]
    fn api_wizard_offers_no_auth_choice_while_openai_does() {
        assert!(!Kind::Api.auth_path_selectable());
        assert!(!Kind::WorkBuddy.auth_path_selectable());
        assert!(!Kind::OurFreeModel.auth_path_selectable());
        assert!(Kind::OpenAi.auth_path_selectable());
    }

    #[test]
    fn footer_buttons_follow_processing_login_resources_and_global_rules() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        api.loading = false;
        api.snapshot = json!({"revision":1,"domains":{}}).into();

        let model = Wizard {
            kind: Kind::Api,
            key_path: KeyPath::Manual,
            mode: Mode::New,
            step: Step::Model,
            provider_id: "provider-a".into(),
            staged_pending_key: true,
            selected_models: ["model-a".into()].into_iter().collect(),
            ..Wizard::default()
        };
        let processing = WizardBusyState::from_parts(
            Some(&Job::CreateProviderForFinish { add_models: true }),
            false,
            false,
            false,
        );
        let buttons = model.footer_buttons(&api, true, processing);
        let close = buttons
            .iter()
            .find(|button| button.action == WizardAction::Close)
            .unwrap();
        assert!(!close.enabled && !close.busy);
        let back = buttons
            .iter()
            .find(|button| button.action == WizardAction::Back)
            .unwrap();
        assert!(!back.enabled && !back.busy);
        let without_models = buttons
            .iter()
            .find(|button| button.action == WizardAction::FinishWithoutModels)
            .unwrap();
        assert!(without_models.enabled && without_models.busy);
        let finish = buttons
            .iter()
            .find(|button| button.action == WizardAction::Advance)
            .unwrap();
        assert!(finish.role == FooterRole::Submit && finish.enabled && finish.busy);
        assert_eq!(
            buttons
                .iter()
                .filter(|b| b.role == FooterRole::Submit)
                .count(),
            1
        );

        let fetch = WizardBusyState::from_parts(Some(&Job::FetchModels), false, false, false);
        let no_pick = Wizard {
            kind: Kind::Api,
            key_path: KeyPath::Manual,
            mode: Mode::New,
            step: Step::Model,
            provider_id: "provider-a".into(),
            staged_pending_key: true,
            selected_models: BTreeSet::new(),
            ..Wizard::default()
        };
        let buttons = no_pick.footer_buttons(&api, true, fetch);
        assert!(
            !buttons
                .iter()
                .find(|button| button.action == WizardAction::Advance)
                .unwrap()
                .enabled
        );
        assert!(
            buttons
                .iter()
                .find(|button| button.action == WizardAction::FinishWithoutModels)
                .unwrap()
                .enabled
        );

        let keys = Wizard {
            kind: Kind::Api,
            key_path: KeyPath::Login,
            mode: Mode::New,
            step: Step::Keys,
            endpoint: "https://relay.example".into(),
            relay_account_id: "account-a".into(),
            ..Wizard::default()
        };
        for busy in [
            WizardBusyState::from_parts(Some(&Job::DetectRelayType), false, false, false),
            WizardBusyState::from_parts(Some(&Job::RefreshRelayResources), false, false, false),
        ] {
            let buttons = keys.footer_buttons(&api, true, busy);
            assert!(
                buttons
                    .iter()
                    .find(|button| button.action == WizardAction::Close)
                    .unwrap()
                    .enabled
            );
            assert!(
                buttons
                    .iter()
                    .find(|button| button.action == WizardAction::Back)
                    .unwrap()
                    .enabled
            );
            let save = buttons
                .iter()
                .find(|button| button.action == WizardAction::FinishProviderOnly)
                .unwrap();
            assert!(!save.enabled && !save.busy);
            assert!(
                !buttons
                    .iter()
                    .find(|button| button.action == WizardAction::Advance)
                    .unwrap()
                    .enabled
            );
        }

        let sign_in = WizardBusyState::from_parts(None, false, true, false);
        let buttons = keys.footer_buttons(&api, true, sign_in);
        assert!(
            buttons
                .iter()
                .find(|button| button.action == WizardAction::Close)
                .unwrap()
                .enabled
        );
        assert!(
            buttons
                .iter()
                .find(|button| button.action == WizardAction::Back)
                .unwrap()
                .enabled
        );
        assert!(
            buttons
                .iter()
                .all(|button| button.action != WizardAction::FinishProviderOnly)
        );
        assert!(
            buttons
                .iter()
                .all(|button| button.action != WizardAction::Advance)
        );

        let global = WizardBusyState::from_parts(None, true, false, false);
        let buttons = keys.footer_buttons(&api, true, global);
        assert!(
            buttons
                .iter()
                .find(|button| button.action == WizardAction::Close)
                .unwrap()
                .enabled,
            "Close only follows processing"
        );
        assert!(
            !buttons
                .iter()
                .find(|button| button.action == WizardAction::Back)
                .unwrap()
                .enabled
        );
        assert!(
            !buttons
                .iter()
                .find(|button| button.action == WizardAction::FinishProviderOnly)
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn official_status_poll_can_be_retired_for_a_control_action() {
        let mut wizard = Wizard {
            pending: Some((11, Job::OfficialAuthStatus)),
            ..Wizard::default()
        };
        wizard.retire_official_status_poll();
        assert!(wizard.pending.is_none());
        assert_eq!(wizard.ignored_requests, vec![11]);

        wizard.pending = Some((12, Job::AddModels));
        wizard.retire_official_status_poll();
        assert!(matches!(
            wizard.pending.as_ref().map(|(_, job)| job),
            Some(Job::AddModels)
        ));
        assert_eq!(wizard.ignored_requests, vec![11]);

        wizard.pending = Some((13, Job::FetchModels));
        wizard.retire_background_pending();
        assert!(wizard.pending.is_none());
        assert_eq!(wizard.ignored_requests, vec![11, 13]);

        wizard.pending = Some((14, Job::AddModels));
        wizard.retire_background_pending();
        assert!(matches!(
            wizard.pending.as_ref().map(|(_, job)| job),
            Some(Job::AddModels)
        ));
        assert_eq!(wizard.ignored_requests, vec![11, 13]);
    }

    #[test]
    fn wizard_footer_wraps_without_changing_geometry_while_saving() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let api = test_api("en");
        let wizard = Wizard {
            kind: Kind::Api,
            key_path: KeyPath::Manual,
            mode: Mode::New,
            step: Step::Model,
            provider_id: "provider-a".into(),
            staged_pending_key: true,
            selected_models: ["model-a".into()].into_iter().collect(),
            ..Wizard::default()
        };
        for en in [false, true] {
            for width in [272., 327., 620.] {
                let _ = ctx.run_ui(Default::default(), |ui| {
                    let layout = |busy| {
                        let buttons = wizard.footer_buttons(&api, en, busy);
                        let rows = footer_rows(ui, &buttons, width);
                        let available = width - 2. * footer_inset(width);
                        assert_eq!(rows.iter().map(Vec::len).sum::<usize>(), 4);
                        assert_eq!(rows.len() == 1, width == 620.);
                        for row in &rows {
                            let occupied = row.iter().map(|(_, w)| w).sum::<f32>()
                                + 6. * row.len().saturating_sub(1) as f32;
                            assert!(occupied <= available);
                            assert!(
                                row.iter()
                                    .all(|(button, w)| *w >= button.control().measured_width(ui))
                            );
                        }
                        rows.iter()
                            .map(|row| row.iter().map(|(_, w)| *w).collect::<Vec<_>>())
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        layout(WizardBusyState::default()),
                        layout(WizardBusyState::from_parts(
                            Some(&Job::AddModels),
                            false,
                            false,
                            false
                        ))
                    );
                });
            }
        }
    }

    #[test]
    fn busy_footer_button_draws_the_shared_spinner_and_remains_pressable() {
        fn click(enabled: bool) -> (bool, egui::Rect) {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let rect = std::cell::Cell::new(Rect::NOTHING);
            let clicked = std::cell::Cell::new(false);
            let frame = |events: Vec<egui::Event>| {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(220., 80.))),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let response = FooterButton {
                                label: "Finish",
                                role: FooterRole::Submit,
                                enabled,
                                busy: true,
                                action: WizardAction::Advance,
                            }
                            .control()
                            .answer_at(
                                ui,
                                Rect::from_min_size(
                                    Pos2::new(40., 24.),
                                    Vec2::new(120., kit::ANSWER_HEIGHT),
                                ),
                                "finish",
                            );
                            assert_eq!(response.rect.height(), kit::ANSWER_HEIGHT);
                            rect.set(response.rect);
                            clicked.set(clicked.get() || response.clicked());
                        });
                    },
                );
            };
            frame(Vec::new());
            let point = rect.get().center();
            frame(vec![egui::Event::PointerMoved(point)]);
            frame(vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            (clicked.get(), rect.get())
        }

        assert!(click(true).0, "an enabled busy button stays pressable");
        assert!(!click(false).0, "a disabled busy button stays inert");

        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(220., 80.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = FooterButton {
                        label: "Finish",
                        role: FooterRole::Submit,
                        enabled: true,
                        busy: true,
                        action: WizardAction::Advance,
                    }
                    .control()
                    .answer_at(
                        ui,
                        Rect::from_min_size(
                            Pos2::new(40., 24.),
                            Vec2::new(120., kit::ANSWER_HEIGHT),
                        ),
                        "finish",
                    );
                });
            },
        );
        let mut loader = false;
        let mut label = None;
        for clipped in &output.shapes {
            match &clipped.shape {
                egui::Shape::Mesh(_) => loader = true,
                egui::Shape::Text(text) if text.galley.text() == "Finish" => {
                    label = Some(text.pos.x);
                }
                _ => {}
            }
        }
        assert!(loader);
        assert!(
            label.is_some_and(|x| x > 40. + 60. - 20.),
            "the label must leave room for the leading spinner"
        );
    }

    #[test]
    fn footer_only_renders_the_validation_error_not_transient_busy_copy() {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        api.loading = false;
        api.snapshot = json!({"revision":1,"domains":{}}).into();
        let wizard = Wizard {
            kind: Kind::Api,
            step: Step::Model,
            fetch_state: FetchState::Loading,
            error: Some("Choose a model".into()),
            ..Wizard::default()
        };
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let busy = WizardBusyState::from_parts(Some(&Job::AddModels), false, false, false);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(620., 46.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        let mut action = WizardAction::None;
                        let buttons = wizard.footer_buttons(&api, true, busy);
                        let rows = footer_rows(ui, &buttons, ui.max_rect().width());
                        wizard.draw_footer(ui, &rows, false, false, &mut action);
                    });
            },
        );
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|text| text == "Choose a model"));
        assert!(!texts.iter().any(|text| text == "Staging changes…"));
        assert!(
            !texts
                .iter()
                .any(|text| text == "Fetching available models…")
        );
    }

    fn test_api(language: &str) -> Api {
        let mut api = Api::new(
            egui::Context::default(),
            "http://127.0.0.1:9".into(),
            None,
            None,
        );
        api.loading = false;
        api.snapshot = json!({"language":language,"revision":1,"domains":{}}).into();
        api
    }

    fn output_texts(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    fn text_center(output: &egui::FullOutput, needle: &str) -> Option<Pos2> {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == needle => {
                    Some(text.pos + text.galley.size() / 2.)
                }
                _ => None,
            })
    }

    fn panel_has_spinner(output: &egui::FullOutput, panel: Rect) -> bool {
        output.shapes.iter().any(|clipped| {
            matches!(&clipped.shape, egui::Shape::Mesh(mesh) if panel.contains(mesh.calc_bounds().center()))
        })
    }

    #[test]
    fn workbuddy_payload_account_and_credit_helpers_match_the_desktop_contract() {
        assert_eq!(workbuddy_status_payload(false), json!({"refresh":false}));
        assert_eq!(workbuddy_status_payload(true), json!({"refresh":true}));
        assert_eq!(
            workbuddy_login_payload("workbuddy-global"),
            json!({"provider":"workbuddy-global"})
        );

        let summary = json!({
            "providers": {
                "workbuddy": {"state":"signed-in","nickname":"Local"},
                "workbuddy-global": {"state":"signed-out","domain":"global.test"}
            }
        });
        assert_eq!(
            workbuddy_account_from_status(&summary, "workbuddy-global"),
            json!({"state":"signed-out","domain":"global.test"})
        );
        assert_eq!(
            workbuddy_account_from_status(&json!({"providers":{"workbuddy":"bad"}}), "workbuddy"),
            json!({})
        );
        assert_eq!(
            workbuddy_account_from_status(&json!({}), "workbuddy"),
            json!({})
        );

        assert_eq!(workbuddy_credits_text(None, true), None);
        assert_eq!(workbuddy_credits_text(Some(&json!({})), true), None);
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"unlimited":true}})), true),
            Some("Unlimited".into())
        );
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"unlimited":true}})), false),
            Some("不限".into())
        );
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"total":7621.44}})), true),
            Some("7621".into())
        );
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"total":0.04}})), true),
            Some("0.04".into())
        );
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"total":0.06}})), true),
            Some("0.06".into())
        );
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"total":0.14}})), true),
            Some("0.1".into())
        );
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"total":0}})), true),
            Some("0".into())
        );
        assert_eq!(
            workbuddy_credits_text(Some(&json!({"credits":{"total":"5"}})), true),
            None
        );
    }

    #[test]
    fn workbuddy_model_step_reads_status_without_blocking_the_other_controls() {
        let mut api = test_api("en");
        let mut wizard = Wizard {
            open: true,
            kind: Kind::WorkBuddy,
            name: "WorkBuddy Test".into(),
            ..Wizard::default()
        };

        wizard.begin_model_step(&mut api);

        assert!(matches!(
            wizard.workbuddy_pending.as_ref().map(|(_, job)| job),
            Some(WorkBuddyJob::Status {
                refresh_models_on_signed_in: false
            })
        ));
        assert!(matches!(
            wizard.pending.as_ref().map(|(_, job)| job),
            Some(Job::FetchModels)
        ));
        let busy = WizardBusyState::from_wizard(&wizard, &api);
        assert!(busy.is_workbuddy_busy());
        assert!(!busy.is_wizard_busy());
        assert!(busy.can_start_action());
        assert!(busy.workbuddy_action_enabled());

        let (status_id, _) = wizard.workbuddy_pending.as_ref().unwrap();
        api.insert_test_reply(
            *status_id,
            Ok(json!({
                "revision":2,
                "action_summary":{
                    "operation":"workbuddy_status",
                    "providers":{"workbuddy":{"state":"signed-out"}}
                }
            })),
        );
        wizard.poll_workbuddy(&mut api);

        assert!(wizard.workbuddy_pending.is_none());
        assert_eq!(
            wizard.workbuddy_account,
            Some(json!({"state":"signed-out"}))
        );
        assert!(!WizardBusyState::from_wizard(&wizard, &api).is_workbuddy_busy());
    }

    #[test]
    fn workbuddy_login_refreshes_the_account_and_then_its_catalog() {
        let mut api = test_api("en");
        let mut wizard = Wizard {
            open: true,
            kind: Kind::WorkBuddyGlobal,
            step: Step::Model,
            name: "WorkBuddy Global".into(),
            ..Wizard::default()
        };

        wizard.begin_workbuddy_login(&mut api);
        let (login_id, _) = wizard.workbuddy_pending.as_ref().expect("login starts");
        api.insert_test_reply(
            *login_id,
            Ok(json!({
                "revision":2,
                "action_summary":{"operation":"workbuddy_login","installed":true}
            })),
        );
        wizard.poll_workbuddy(&mut api);

        assert!(matches!(
            wizard.workbuddy_pending.as_ref().map(|(_, job)| job),
            Some(WorkBuddyJob::Status {
                refresh_models_on_signed_in: true
            })
        ));
        let (status_id, _) = wizard.workbuddy_pending.as_ref().unwrap();
        api.insert_test_reply(
            *status_id,
            Ok(json!({
                "revision":3,
                "action_summary":{
                    "operation":"workbuddy_status",
                    "providers":{"workbuddy-global":{
                        "state":"signed-in",
                        "nickname":"Tester",
                        "domain":"global.test",
                        "credits":{"total":42.4}
                    }}
                }
            })),
        );
        wizard.poll_workbuddy(&mut api);

        assert!(wizard.workbuddy_pending.is_none());
        assert!(wizard.workbuddy_signed_in());
        assert_eq!(
            wizard.workbuddy_account.as_ref().unwrap()["nickname"],
            "Tester"
        );
        let (fetch_id, _) = wizard
            .pending
            .as_ref()
            .expect("signed-in catalog fetch starts");
        assert!(matches!(
            wizard.pending.as_ref().map(|(_, job)| job),
            Some(Job::FetchModels)
        ));
        assert_eq!(wizard.fetch_state, FetchState::Loading);

        api.insert_test_reply(
            *fetch_id,
            Ok(json!({
                "revision":4,
                "action_summary":{
                    "operation":"workbuddy_models",
                    "available":true,
                    "models":[{"id":"hy3","publicName":"HY 3"}],
                    "status":{"state":"signed-in","nickname":"Tester","domain":"global.test"}
                }
            })),
        );
        wizard.poll(&mut api);

        assert_eq!(wizard.fetch_state, FetchState::Ready);
        assert_eq!(wizard.models.len(), 1);
        assert_eq!(wizard.models[0].id, "hy3");
        assert_eq!(wizard.models[0].label, "HY 3");
        assert!(wizard.selected_models.is_empty());
    }

    #[test]
    fn workbuddy_model_choices_show_rates_without_changing_case_sensitive_ids() {
        let mut wizard = Wizard {
            kind: Kind::WorkBuddy,
            ..Wizard::default()
        };
        wizard.apply_fetch(&json!({
            "action_summary": {
                "operation": "workbuddy_models",
                "available": true,
                "models": [
                    {
                        "id": "DeepSeek-V4.1-Flash",
                        "name": "DeepSeek-V4.1-Flash",
                        "publicName": "deepseek-v4.1-flash",
                        "creditMultiplier": 0
                    },
                    {
                        "id": "deepseek-v4.1-flash-paid",
                        "name": "DeepSeek-V4.1-Flash",
                        "publicName": "deepseek-v4.1-flash",
                        "creditMultiplier": 0.11
                    }
                ]
            }
        }));

        assert_eq!(
            wizard
                .models
                .iter()
                .map(|model| (model.id.as_str(), model.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("DeepSeek-V4.1-Flash", "DeepSeek-V4.1-Flash · x0.00"),
                ("deepseek-v4.1-flash-paid", "DeepSeek-V4.1-Flash · x0.11")
            ]
        );

        wizard
            .selected_models
            .extend(wizard.models.iter().map(|model| model.id.clone()));
        let rows = wizard.model_rows();
        assert_eq!(
            rows.iter()
                .map(|row| row["upstream_model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["DeepSeek-V4.1-Flash", "deepseek-v4.1-flash-paid"]
        );
    }

    #[test]
    fn workbuddy_login_reports_the_missing_desktop_app_in_both_languages() {
        for (language, expected) in [
            (
                "en",
                "The WorkBuddy desktop app is not installed on this machine: install it and sign in before its catalog can be read.",
            ),
            (
                "zh-Hans",
                "本机没有安装 WorkBuddy 桌面应用：安装并登录后才能读取它的模型目录。",
            ),
        ] {
            let mut api = test_api(language);
            let mut wizard = Wizard {
                open: true,
                kind: Kind::WorkBuddy,
                step: Step::Model,
                name: "WorkBuddy".into(),
                ..Wizard::default()
            };
            wizard.begin_workbuddy_login(&mut api);
            let (login_id, _) = wizard.workbuddy_pending.as_ref().unwrap();
            api.insert_test_reply(
                *login_id,
                Ok(json!({
                    "action_summary":{"operation":"workbuddy_login","installed":false}
                })),
            );
            wizard.poll_workbuddy(&mut api);

            assert_eq!(wizard.error.as_deref(), Some(expected));
            assert!(wizard.workbuddy_pending.is_none());
            assert!(!WizardBusyState::from_wizard(&wizard, &api).is_workbuddy_busy());
        }
    }

    #[test]
    fn workbuddy_busy_state_stays_live_only_for_its_own_action() {
        let loading = WizardBusyState::default().with_workbuddy_busy(true);
        assert!(loading.is_workbuddy_busy());
        assert!(!loading.is_wizard_busy());
        assert!(loading.can_start_action());
        assert!(loading.workbuddy_action_enabled());

        let other_work = WizardBusyState::from_parts(Some(&Job::AddModels), false, false, false)
            .with_workbuddy_busy(true);
        assert!(other_work.is_wizard_busy());
        assert!(other_work.workbuddy_action_enabled());

        let blocked_workbuddy =
            WizardBusyState::from_parts(Some(&Job::AddModels), false, false, false);
        assert!(!blocked_workbuddy.workbuddy_action_enabled());
    }

    #[test]
    fn workbuddy_block_renders_account_credit_busy_copy_and_the_shared_spinner() {
        let render = |wizard: &Wizard, busy: WizardBusyState, en: bool| {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(620., 400.))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let mut action = WizardAction::None;
                            let height = wizard.draw_workbuddy_model_block(
                                ui,
                                50.,
                                520.,
                                60.,
                                en,
                                busy,
                                &mut action,
                            );
                            assert!(height > 80.);
                        });
                },
            );
            let texts = output_texts(&output);
            (output, texts)
        };
        let association =
            "Pick the models this provider should carry: finishing creates them with the provider.";
        let signed_in = Wizard {
            kind: Kind::WorkBuddy,
            workbuddy_account: Some(json!({
                "state":"signed-in",
                "nickname":"Tester",
                "domain":"example.test",
                "credits":{"total":7621.44}
            })),
            ..Wizard::default()
        };
        let (_, texts) = render(&signed_in, WizardBusyState::default(), true);
        for expected in [
            "Signed in",
            "Open WorkBuddy",
            "Account: Tester · example.test",
            "Remaining credit: 7621",
            association,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected}"
            );
        }
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("Sign in to the WorkBuddy"))
        );

        let localized = Wizard {
            kind: Kind::WorkBuddyGlobal,
            workbuddy_account: Some(json!({
                "state":"signed-in",
                "nickname":"",
                "domain":"global.test",
                "credits":{"unlimited":true}
            })),
            ..Wizard::default()
        };
        let (_, texts) = render(&localized, WizardBusyState::default(), false);
        for expected in [
            "已登录",
            "打开 WorkBuddy",
            "账号: 不适用 · global.test",
            "剩余积分: 不限",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected}"
            );
        }

        let signed_out = Wizard {
            kind: Kind::WorkBuddy,
            ..Wizard::default()
        };
        let busy = WizardBusyState::default().with_workbuddy_busy(true);
        let (output, texts) = render(&signed_out, busy, true);
        for expected in [
            "Loading...",
            "Open WorkBuddy",
            "Sign in to the WorkBuddy desktop app first.",
            association,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected}"
            );
        }
        assert!(panel_has_spinner(
            &output,
            Rect::from_min_size(Pos2::ZERO, Vec2::new(620., 400.))
        ));
    }

    #[test]
    fn workbuddy_status_busy_keeps_model_controls_interactive() {
        let mut api = test_api("en");
        let mut wizard = Wizard {
            open: true,
            kind: Kind::WorkBuddy,
            step: Step::Model,
            name: "WorkBuddy Test".into(),
            fetch_state: FetchState::Ready,
            models: vec![ModelChoice {
                id: "catalog-model".into(),
                label: "catalog-model".into(),
                capabilities: Value::Null,
            }],
            workbuddy_account: Some(json!({
                "state":"signed-in","nickname":"Tester","domain":"test",
                "credits":{"total":10}
            })),
            ..Wizard::default()
        };
        let busy = WizardBusyState::default().with_workbuddy_busy(true);
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut action = WizardAction::None;
        let mut frame = |events: Vec<egui::Event>, action: &mut WizardAction| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(620., 600.))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            wizard
                                .draw_model_step(ui, &mut api, 50., 520., 554., true, busy, action);
                        });
                },
            )
        };

        let first = frame(Vec::new(), &mut action);
        let refresh = text_center(&first, "Refresh model list").expect("refresh command");
        let model = text_center(&first, "catalog-model").expect("model checkbox");
        let _ = frame(vec![egui::Event::PointerMoved(refresh)], &mut action);
        action = WizardAction::None;
        let _ = frame(
            vec![
                egui::Event::PointerMoved(refresh),
                egui::Event::PointerButton {
                    pos: refresh,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: refresh,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut action,
        );
        assert_eq!(action, WizardAction::Refresh);

        action = WizardAction::None;
        let _ = frame(vec![egui::Event::PointerMoved(model)], &mut action);
        let _ = frame(
            vec![
                egui::Event::PointerMoved(model),
                egui::Event::PointerButton {
                    pos: model,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: model,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut action,
        );
        assert!(wizard.selected_models.contains("catalog-model"));
    }

    #[test]
    fn relay_origin_display_matches_the_normalized_sign_in_site() {
        assert_eq!(relay_origin_display(""), "");
        assert_eq!(
            relay_origin_display("  relay.example.test/login/  "),
            "https://relay.example.test"
        );
        assert_eq!(
            relay_origin_display("HTTPS://Example.test/dashboard/"),
            "HTTPS://Example.test"
        );
        assert_eq!(
            relay_origin_display("http://127.0.0.1:43319/v1/v1/"),
            "http://127.0.0.1:43319"
        );
        assert_eq!(
            relay_origin_display("https://relay.test:8443/prefix/sign-in/"),
            "https://relay.test:8443/prefix"
        );
    }

    #[test]
    fn relay_sign_in_panel_replaces_the_step_body_and_cancels_from_its_button() {
        let wizard = Wizard {
            open: true,
            kind: Kind::Api,
            key_path: KeyPath::Manual,
            step: Step::Keys,
            endpoint: "https://relay.example.test/login/".into(),
            name: "Relay".into(),
            ..Wizard::default()
        };
        let busy = WizardBusyState::from_parts(None, false, true, false);
        assert!(busy.is_sign_in_active());
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let tokens = crate::theme::Tokens::from_context(&ctx);
        let mut api = test_api("en");
        let mut wizard = wizard;
        let mut action = WizardAction::None;
        let mut frame = |events: Vec<egui::Event>, action: &mut WizardAction| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(620., 600.))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            wizard.draw_content(
                                ui, &mut api, 50., 520., 554., true, false, busy, action,
                            );
                        });
                },
            )
        };

        let first = frame(Vec::new(), &mut action);
        let texts = output_texts(&first);
        for expected in [
            "Sign in",
            "https://relay.example.test",
            "The station opened its sign-in page in its own window; finish there and this window returns by itself.",
            "Stop signing in",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Add via"));
        assert!(!texts.iter().any(|text| text == "Select an API key"));

        let panel_shape = first
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(shape)
                    if (shape.rect.width() - 520.).abs() < 0.1 && shape.rect.height() >= 160. =>
                {
                    Some(shape)
                }
                _ => None,
            })
            .expect("sign-in panel");
        assert!((panel_shape.rect.left() - 50.).abs() < 0.1);
        assert!((panel_shape.rect.top() - FORM_TOP).abs() < 0.1);
        assert_eq!(panel_shape.corner_radius.nw, 7);
        assert_eq!(panel_shape.fill, tokens.background);
        assert!(first.shapes.iter().any(|clipped| match &clipped.shape {
            egui::Shape::Rect(shape) => {
                (shape.rect.min - panel_shape.rect.min).length_sq() < 0.01
                    && (shape.rect.width() - panel_shape.rect.width()).abs() < 0.01
                    && (shape.rect.height() - panel_shape.rect.height()).abs() < 0.01
                    && (shape.stroke.width - 1.).abs() < 0.01
                    && shape.stroke.color == tokens.border
            }
            _ => false,
        }));
        assert!(panel_has_spinner(&first, panel_shape.rect));

        let stop = text_center(&first, "Stop signing in").expect("stop button");
        let _ = frame(vec![egui::Event::PointerMoved(stop)], &mut action);
        action = WizardAction::None;
        let _ = frame(
            vec![
                egui::Event::PointerMoved(stop),
                egui::Event::PointerButton {
                    pos: stop,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: stop,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut action,
        );
        assert_eq!(action, WizardAction::CancelRelaySignIn);
    }

    #[test]
    fn relay_sign_in_failure_is_stored_separately_and_late_success_clears_it() {
        let mut api = test_api("en");
        let mut wizard = Wizard {
            open: true,
            kind: Kind::Api,
            key_path: KeyPath::Login,
            step: Step::Keys,
            endpoint: "https://relay.example.test".into(),
            name: "Relay".into(),
            ..Wizard::default()
        };
        wizard.relay.start_browser_login(
            &mut api,
            json!({"account_id":"pending-account","origin":"https://relay.example.test"}),
        );
        let start_id = wizard.relay.pending_request_id().unwrap();
        api.insert_test_reply(
            start_id,
            Ok(json!({"status":"waiting","login_id":"login-1"})),
        );
        wizard.poll(&mut api);
        assert!(wizard.relay.sign_in_active());
        let poll_id = wizard.relay.pending_request_id().unwrap();
        api.insert_test_reply(poll_id, Ok(json!({"status":"closed"})));
        wizard.poll(&mut api);

        assert!(!wizard.relay.sign_in_active());
        assert_eq!(
            wizard.login_failure.as_deref(),
            Some("The sign-in window was closed before sign-in finished (closed).")
        );
        assert!(wizard.error.is_none());

        wizard.relay.start_browser_login(
            &mut api,
            json!({"account_id":"pending-account-2","origin":"https://relay.example.test"}),
        );
        let start_id = wizard.relay.pending_request_id().unwrap();
        api.insert_test_reply(
            start_id,
            Ok(json!({"status":"waiting","login_id":"login-2"})),
        );
        wizard.poll(&mut api);
        let poll_id = wizard.relay.pending_request_id().unwrap();
        api.insert_test_reply(
            poll_id,
            Ok(json!({
                "status":"signed_in",
                "account_id":"account-2",
                "username":"Tester",
                "remember_password":true
            })),
        );
        wizard.poll(&mut api);

        assert_eq!(wizard.relay_account_id, "account-2");
        assert!(wizard.login_failure.is_none());
        assert!(!wizard.relay.sign_in_active());
    }

    #[test]
    fn detect_type_failure_uses_the_separate_login_failure_message() {
        for (language, expected) in [
            (
                "en",
                "Could not detect the relay type. Check the URL or choose it manually.",
            ),
            ("zh-Hans", "无法识别中转站类别。请检查 URL 或手动选择。"),
        ] {
            let mut api = test_api(language);
            let id = api.dispatch(
                "relay_accounts",
                "detect_type",
                json!({"origin":"https://relay.example.test"}),
            );
            api.insert_test_reply(
                id,
                Ok(json!({
                    "revision":2,
                    "action_summary":{
                        "operation":"relay_accounts.detect_type",
                        "detected_type":"unknown"
                    }
                })),
            );
            let mut wizard = Wizard {
                open: true,
                kind: Kind::Api,
                key_path: KeyPath::Login,
                step: Step::Keys,
                endpoint: "https://relay.example.test".into(),
                pending: Some((id, Job::DetectRelayType)),
                ..Wizard::default()
            };
            wizard.poll(&mut api);

            assert_eq!(wizard.login_failure.as_deref(), Some(expected));
            assert!(wizard.error.is_none());
            assert!(!wizard.relay.sign_in_active());
        }
    }

    #[test]
    fn footer_renders_login_failure_once_and_validation_takes_precedence() {
        let mut api = test_api("en");
        let failure = "The sign-in window was closed before sign-in finished (closed).";
        let mut wizard = Wizard {
            open: true,
            kind: Kind::Api,
            key_path: KeyPath::Login,
            step: Step::Keys,
            endpoint: "https://relay.example.test".into(),
            name: "Relay".into(),
            relay_account_id: "account-a".into(),
            login_failure: Some(failure.into()),
            ..Wizard::default()
        };
        let draw = |wizard: &mut Wizard, api: &mut Api| {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(620., 600.))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let full = ui.max_rect();
                            let footer = Rect::from_min_max(
                                Pos2::new(full.left(), full.bottom() - FOOTER_HEIGHT),
                                full.max,
                            );
                            let mut action = WizardAction::None;
                            let mut body = ui.new_child(egui::UiBuilder::new().max_rect(
                                Rect::from_min_max(full.min, Pos2::new(full.right(), footer.top())),
                            ));
                            wizard.draw_content(
                                &mut body,
                                api,
                                50.,
                                520.,
                                footer.top(),
                                true,
                                false,
                                WizardBusyState::default(),
                                &mut action,
                            );
                            let mut footer_ui =
                                ui.new_child(egui::UiBuilder::new().max_rect(footer));
                            let buttons =
                                wizard.footer_buttons(api, true, WizardBusyState::default());
                            let rows = footer_rows(&footer_ui, &buttons, footer.width());
                            wizard.draw_footer(&mut footer_ui, &rows, false, false, &mut action);
                        });
                },
            )
        };

        let output = draw(&mut wizard, &mut api);
        let matching: Vec<&egui::epaint::TextShape> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == failure => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(matching.len(), 1, "the failure is drawn only in the footer");
        assert!(matching[0].galley.rows.len() <= 2);

        wizard.error = Some("Enter a valid URL.".into());
        let output = draw(&mut wizard, &mut api);
        let texts = output_texts(&output);
        assert!(texts.iter().any(|text| text == "Enter a valid URL."));
        assert!(!texts.iter().any(|text| text == failure));
    }

    #[test]
    fn our_free_model_channel_survives_the_common_auth_kind() {
        let provider = json!({"auth_kind":"our_free_model_login","channel":"kilo"});
        assert!(provider_kind_of(&provider) == Kind::OurFreeModelKilo);
        assert!(
            provider_service_channel("our_free_model_login", "kilo") == Service::OurFreeModelKilo
        );
        assert!(provider_service_channel("our_free_model_login", "") == Service::OurFreeModel);
        assert_eq!(
            Kind::OurFreeModelKilo.service_kind(),
            Some("our_free_model_login")
        );
    }
}

pub(super) fn provider_service(kind: &str) -> Service {
    match kind {
        "workbuddy_login" | "workbuddy" => Service::WorkBuddy,
        "workbuddy_global_login" | "workbuddy-global" => Service::WorkBuddyGlobal,
        "our_free_model_login" | "our_free_model" => Service::OurFreeModel,
        "our_free_model_kilo" | "kilo_login" => Service::OurFreeModelKilo,
        _ => Service::None,
    }
}

pub(super) fn provider_service_channel(kind: &str, channel: &str) -> Service {
    if matches!(channel.trim(), "kilo")
        && matches!(
            kind,
            "our_free_model_login" | "our_free_model" | "our_free_model_kilo" | "kilo_login"
        )
    {
        Service::OurFreeModelKilo
    } else {
        provider_service(kind)
    }
}
