use crate::Api;
use crate::SemiboldText;
use crate::kit;
use crate::theme::{SUCCESS, ThemeTokens, WARNING};
use base64::{Engine, engine::general_purpose::STANDARD};
use eframe::egui::{self, RichText};
use serde_json::json;
use std::sync::mpsc;

const FILE_NAME: &str = "young-router-data.json";
const SECTIONS: [(&str, &str, &str); 7] = [
    ("providers_models", "供应商与模型", "Providers & Models"),
    ("runtime", "运行时", "Runtime"),
    ("relay_accounts", "供应商账号", "Provider accounts"),
    ("codex", "Codex", "Codex"),
    ("claude", "Claude", "Claude"),
    ("webdav", "WebDAV 设置", "WebDAV Settings"),
    ("language", "语言", "Language"),
];

pub(super) struct Packages {
    pending: Option<(u64, Step)>,
    file: Option<mpsc::Receiver<FileResult>>,
    preview: Option<ImportPreview>,
    export_selected: [bool; SECTIONS.len()],
    import_status: Option<Status>,
    export_status: Option<Status>,
    confirming: bool,
}

impl Default for Packages {
    fn default() -> Self {
        Self {
            pending: None,
            file: None,
            preview: None,
            export_selected: [true; SECTIONS.len()],
            import_status: None,
            export_status: None,
            confirming: false,
        }
    }
}

#[derive(Clone)]
struct ImportPreview {
    token: String,
    revision: u64,
    detected: [bool; SECTIONS.len()],
    selected: [bool; SECTIONS.len()],
    replaces_draft: [bool; SECTIONS.len()],
    staged: Option<[bool; SECTIONS.len()]>,
}

#[derive(Clone)]
struct Status {
    error: bool,
    text: String,
}

impl Status {
    fn success(text: &str) -> Self {
        Self {
            error: false,
            text: text.to_owned(),
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            error: true,
            text: text.into(),
        }
    }
}

enum FileResult {
    Picked(String, Vec<u8>),
    Saved,
    Cancelled,
    Error(String),
}

enum Step {
    Destination(Vec<&'static str>),
    Export,
    Download,
    Upload,
    Preview,
    Import,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackageActionState {
    pending_inspect: bool,
    pending_import: bool,
    pending_export: bool,
    busy: bool,
    inspect_enabled: bool,
    import_enabled: bool,
    export_enabled: bool,
}

fn package_action_state(
    pending: Option<&Step>,
    file_open: bool,
    other_busy: bool,
) -> PackageActionState {
    let pending_inspect = file_open || matches!(pending, Some(Step::Upload | Step::Preview));
    let pending_import = matches!(pending, Some(Step::Import));
    let pending_export = matches!(
        pending,
        Some(Step::Destination(_) | Step::Export | Step::Download)
    );
    PackageActionState {
        pending_inspect,
        pending_import,
        pending_export,
        busy: other_busy || pending_inspect || pending_import || pending_export,
        inspect_enabled: kit::busy_action_enabled(
            pending_inspect,
            other_busy || pending_import || pending_export,
        ),
        import_enabled: kit::busy_action_enabled(
            pending_import,
            other_busy || pending_inspect || pending_export,
        ),
        export_enabled: kit::busy_action_enabled(
            pending_export,
            other_busy || pending_inspect || pending_import,
        ),
    }
}

fn localized<'a>(en: bool, english: &'a str, chinese: &'a str) -> &'a str {
    if en { english } else { chinese }
}

fn section_labels(flags: &[bool; SECTIONS.len()], en: bool) -> Vec<&'static str> {
    SECTIONS
        .iter()
        .enumerate()
        .filter(|(index, _)| flags[*index])
        .map(|(_, (_, chinese, english))| if en { *english } else { *chinese })
        .collect()
}

fn warning(ui: &mut egui::Ui, text: &str) {
    let tokens = ui.tokens();
    egui::Frame::NONE
        .fill(tokens.warning_surface())
        .stroke(egui::Stroke::new(1.0_f32, tokens.warning_border()))
        .corner_radius(4.)
        .inner_margin(egui::Margin::symmetric(7, 5))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).size(13.).color(WARNING)).wrap());
        });
}

fn status_label(ui: &mut egui::Ui, status: &Status) {
    // The result stands on the row beside the button that produced it: a
    // secondary line, wrapped rather than cut, like every other pane status.
    let color = if status.error {
        ui.tokens().destructive
    } else {
        SUCCESS
    };
    ui.add(egui::Label::new(RichText::new(status.text.as_str()).size(12.).color(color)).wrap());
}

struct SectionList<'a> {
    available: &'a [bool; SECTIONS.len()],
    selected: &'a mut [bool; SECTIONS.len()],
    selection_disabled: bool,
    change_busy: bool,
    change_other_busy: bool,
    english: bool,
    summary: &'a str,
    change_file: bool,
    selection_tool: bool,
}

impl SectionList<'_> {
    fn show(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed_file = false;
        let compact = ui.available_width() < SECTION_BREAKPOINT;
        let layout = if compact {
            egui::Layout::top_down(egui::Align::Min)
        } else {
            egui::Layout::left_to_right(egui::Align::Min)
        };
        ui.with_layout(layout, |ui| {
            ui.spacing_mut().item_spacing.x = 6.;
            if !compact {
                ui.add_space(8.);
            }
            ui.add_sized(
                [128., 26.],
                egui::Label::new(localized(self.english, "Sections", "配置项"))
                    .truncate()
                    .halign(egui::Align::Min),
            );
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.;
                ui.spacing_mut().interact_size.y = 22.;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.;
                    ui.add(
                        egui::Label::new(
                            RichText::new(self.summary)
                                .size(13.)
                                .color(ui.tokens().muted_foreground),
                        )
                        .wrap(),
                    );
                    if self.change_file
                        && kit::Button::secondary(localized(
                            self.english,
                            "Choose another…",
                            "重新选择…",
                        ))
                        .icon(&shadcn_egui::icons::lucide::FOLDER_OPEN)
                        .enabled(kit::busy_action_enabled(
                            self.change_busy,
                            self.change_other_busy,
                        ))
                        .busy(self.change_busy)
                        .show(ui)
                        .clicked()
                        && !self.change_busy
                    {
                        changed_file = true;
                    }
                    if self.selection_tool {
                        let available_count = self.available.iter().filter(|value| **value).count();
                        let selected_count = self
                            .available
                            .iter()
                            .zip(self.selected.iter())
                            .filter(|(available, selected)| **available && **selected)
                            .count();
                        let all = available_count > 0 && selected_count == available_count;
                        let label = if all {
                            localized(self.english, "Select none", "全不选")
                        } else {
                            localized(self.english, "Select all", "全选")
                        };
                        if kit::Button::secondary(label)
                            .enabled(!self.selection_disabled && available_count > 0)
                            .show(ui)
                            .clicked()
                        {
                            for index in 0..SECTIONS.len() {
                                self.selected[index] = !all && self.available[index];
                            }
                        }
                    }
                });
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.;
                    for (index, (_, chinese, english)) in SECTIONS.iter().enumerate() {
                        if self.available[index] {
                            crate::providers::native_checkbox(
                                ui,
                                &mut self.selected[index],
                                if self.english { *english } else { *chinese },
                                !self.selection_disabled,
                            );
                        }
                    }
                });
            });
        });
        changed_file
    }
}

impl Packages {
    fn choose(&mut self, ctx: &egui::Context, bytes: Option<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        self.file = Some(rx);
        let ctx = ctx.clone();
        let done = move |answer| {
            let _ = tx.send(answer);
            ctx.request_repaint();
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let dialog = rfd::FileDialog::new().add_filter("JSON", &["json"]);
            let result = if let Some(content) = bytes {
                dialog
                    .set_file_name(FILE_NAME)
                    .save_file()
                    .map(|path| std::fs::write(path, content).map(|_| FileResult::Saved))
            } else {
                dialog.pick_file().map(|path| {
                    std::fs::read(&path).map(|data| {
                        FileResult::Picked(
                            path.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned(),
                            data,
                        )
                    })
                })
            };
            done(result.map_or(FileResult::Cancelled, |result| {
                result.unwrap_or_else(|error| FileResult::Error(error.to_string()))
            }));
        }
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(async move {
            let dialog = rfd::AsyncFileDialog::new().add_filter("JSON", &["json"]);
            if let Some(content) = bytes {
                if let Some(file) = dialog.set_file_name(FILE_NAME).save_file().await {
                    done(match file.write(&content).await {
                        Ok(_) => FileResult::Saved,
                        Err(error) => FileResult::Error(error.to_string()),
                    });
                    return;
                }
            } else if let Some(file) = dialog.pick_file().await {
                done(FileResult::Picked(file.file_name(), file.read().await));
                return;
            }
            done(FileResult::Cancelled);
        });
    }

    fn start_import(&mut self, api: &mut Api, preview: &ImportPreview) {
        if self.pending.is_some() || self.file.is_some() {
            return;
        }
        let sections: Vec<&'static str> = SECTIONS
            .iter()
            .enumerate()
            .filter(|(index, _)| preview.selected[*index])
            .map(|(_, (key, _, _))| *key)
            .collect();
        if sections.is_empty() {
            return;
        }
        self.confirming = false;
        self.import_status = None;
        let id = api.ipc(
            "import",
            json!({
                "sections": sections,
                "revision": preview.revision,
                "import_plan_token": preview.token,
            }),
        );
        self.pending = Some((id, Step::Import));
    }

    fn start_export(&mut self, api: &mut Api) {
        if self.pending.is_some() || self.file.is_some() {
            return;
        }
        let sections: Vec<&'static str> = SECTIONS
            .iter()
            .enumerate()
            .filter(|(index, _)| self.export_selected[*index])
            .map(|(_, (key, _, _))| *key)
            .collect();
        if sections.is_empty() {
            return;
        }
        self.export_status = None;
        let id = api.host(
            "/host/file-download",
            json!({"purpose": "export", "name": FILE_NAME}),
        );
        self.pending = Some((id, Step::Destination(sections)));
    }

    fn poll(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        let en = api.english();
        if let Some(rx) = &self.file
            && let Ok(result) = rx.try_recv()
        {
            self.file = None;
            match result {
                FileResult::Picked(_, data) if data.len() > 6 * 1024 * 1024 => {
                    self.import_status = Some(Status::error(localized(
                        en,
                        "The configuration package cannot exceed 6 MiB.",
                        "配置包不能超过 6 MiB。",
                    )));
                }
                FileResult::Picked(name, data) => {
                    self.preview = None;
                    self.import_status = None;
                    let payload = json!({
                        "name": name,
                        "size": data.len(),
                        "purpose": "import",
                        "data": STANDARD.encode(data),
                    });
                    let id = api.host("/host/file-upload", payload);
                    self.pending = Some((id, Step::Upload));
                }
                FileResult::Saved => {
                    self.export_status = Some(Status::success(localized(
                        en,
                        "Export complete",
                        "导出完成",
                    )));
                }
                FileResult::Cancelled => {
                    self.export_status = None;
                }
                FileResult::Error(error) => {
                    self.export_status = Some(Status::error(localized(
                        en,
                        "File operation failed.",
                        "文件操作失败。",
                    )));
                    api.error(error);
                }
            }
        }
        let Some((id, _)) = &self.pending else {
            return;
        };
        let Some(reply) = api.take(*id) else {
            return;
        };
        let (_, step) = self.pending.take().unwrap();
        let import_step = matches!(&step, Step::Upload | Step::Preview | Step::Import);
        match (step, reply) {
            (Step::Destination(sections), Ok(value)) => {
                let id = api.ipc(
                    "export",
                    json!({
                        "sections": sections,
                        "destination_token": value["token"],
                    }),
                );
                self.pending = Some((id, Step::Export));
            }
            (Step::Export, Ok(value)) => {
                let id = api.host("/host/file-download", json!({"token": value["token"]}));
                self.pending = Some((id, Step::Download));
            }
            (Step::Download, Ok(value)) => {
                match value["data"]
                    .as_str()
                    .and_then(|data| STANDARD.decode(data).ok())
                {
                    Some(data) => self.choose(ui.ctx(), Some(data)),
                    None => {
                        self.export_status = Some(Status::error(localized(
                            en,
                            "The exported file is empty.",
                            "导出的文件内容为空。",
                        )));
                    }
                }
            }
            (Step::Upload, Ok(value)) => {
                let id = api.ipc(
                    "import_preview",
                    json!({
                        "source_token": value["token"],
                        "revision": api.snapshot["revision"],
                    }),
                );
                self.pending = Some((id, Step::Preview));
            }
            (Step::Preview, Ok(value)) => {
                let mut detected = [false; SECTIONS.len()];
                for (index, (key, _, _)) in SECTIONS.iter().enumerate() {
                    detected[index] = value["detected_sections"]
                        .as_array()
                        .is_some_and(|sections| sections.iter().any(|section| section == key));
                }
                let replaces_draft = std::array::from_fn(|index| {
                    value["preview"][SECTIONS[index].0]["will_replace_draft"] == true
                });
                self.preview = Some(ImportPreview {
                    token: value["import_plan_token"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    revision: value["revision"].as_u64().unwrap_or_default(),
                    detected,
                    selected: detected,
                    replaces_draft,
                    staged: None,
                });
                self.import_status = Some(Status::success(localized(
                    en,
                    "Importable configuration detected",
                    "已识别可导入的配置",
                )));
                self.confirming = false;
            }
            (Step::Import, Ok(value)) => {
                let mut staged = [false; SECTIONS.len()];
                if let Some(preview) = &mut self.preview {
                    for (index, (key, _, _)) in SECTIONS.iter().enumerate() {
                        staged[index] = value["draft_domains"]
                            .as_array()
                            .is_some_and(|sections| sections.iter().any(|section| section == key));
                    }
                    preview.staged = Some(staged);
                }
                self.import_status = Some(Status::success(localized(
                    en,
                    "Imported the selected sections.",
                    "已导入所选配置。",
                )));
                api.refresh();
            }
            (_, Err(error)) => {
                let failed = Status::error(error);
                if import_step {
                    self.import_status = Some(failed);
                } else {
                    self.export_status = Some(failed);
                }
            }
        }
    }

    fn show_confirmation(&mut self, ui: &mut egui::Ui, api: &mut Api) {
        if !self.confirming {
            return;
        }
        let en = api.english();
        let Some(preview) = &self.preview else {
            self.confirming = false;
            return;
        };
        let mut selected_replacement = [false; SECTIONS.len()];
        for index in 0..SECTIONS.len() {
            selected_replacement[index] = preview.selected[index] && preview.replaces_draft[index];
        }
        let labels = section_labels(&selected_replacement, en).join(" · ");
        let message = if en {
            format!("Importing replaces unsaved changes in: {labels}")
        } else {
            format!("导入会替换以下未保存的更改：{labels}")
        };
        let modal =
            egui::Modal::new(egui::Id::new("package-import-confirm")).show(ui.ctx(), |ui| {
                ui.set_max_width((ui.ctx().content_rect().width() - 48.).clamp(120., 420.));
                ui.label(
                    egui::RichText::new(localized(en, "Import", "导入"))
                        .size(crate::UI_FONT_SIZE)
                        .semibold(),
                );
                ui.add_space(8.);
                ui.label(message);
                ui.add_space(12.);
                let cancel = kit::Button::secondary(localized(en, "Cancel", "取消"));
                let replace =
                    kit::Button::destructive(localized(en, "Replace and import", "覆盖并导入"));
                let room = ui.available_width();
                let half = (room - ui.spacing().item_spacing.x) * 0.5;
                let width = if half >= cancel.measured_width(ui).max(replace.measured_width(ui)) {
                    half
                } else {
                    room
                };
                ui.horizontal_wrapped(|ui| {
                    let cancel = cancel.answer(ui, width).clicked();
                    let confirm = replace.answer(ui, width).clicked();
                    (cancel, confirm)
                })
                .inner
            });
        let (cancel, confirm) = modal.inner;
        if cancel || modal.should_close() {
            self.confirming = false;
        } else if confirm {
            let preview = self.preview.clone();
            if let Some(preview) = preview {
                self.start_import(api, &preview);
            }
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        _changed: bool,
        exporting: bool,
    ) -> bool {
        self.poll(ui, api);
        let en = api.english();
        let other_busy = api.committing;
        let actions = package_action_state(
            self.pending.as_ref().map(|(_, step)| step),
            self.file.is_some(),
            other_busy,
        );
        let PackageActionState {
            pending_inspect,
            pending_import: pending_import_action,
            pending_export: pending_export_action,
            busy,
            inspect_enabled,
            import_enabled,
            export_enabled,
        } = actions;
        ui.spacing_mut().item_spacing.y = BLOCK_GAP;
        if exporting {
            pane_hint(
                ui,
                localized(
                    en,
                    "Select the configuration areas to export, then choose where to save the file.",
                    "选择要导出的配置项，然后选择保存位置。",
                ),
            );
            let available = [true; SECTIONS.len()];
            let selected_count = self.export_selected.iter().filter(|value| **value).count();
            let summary = if en {
                format!("{selected_count} selected")
            } else {
                format!("已选择 {selected_count} 项")
            };
            let status = self.export_status.clone();
            let mut export_clicked = false;
            field(ui, |ui| {
                SectionList {
                    available: &available,
                    selected: &mut self.export_selected,
                    selection_disabled: busy,
                    change_busy: false,
                    change_other_busy: busy,
                    english: en,
                    summary: &summary,
                    change_file: false,
                    selection_tool: true,
                }
                .show(ui);
                action_row(ui, |ui| {
                    export_clicked =
                        kit::Button::primary(localized(en, "Export selected", "导出所选项"))
                            .icon(&shadcn_egui::icons::lucide::DOWNLOAD)
                            .enabled(export_enabled && selected_count > 0)
                            .busy(pending_export_action)
                            .show(ui)
                            .clicked();
                    if let Some(status) = &status {
                        status_label(ui, status);
                    }
                });
                help_slot(ui, |ui| {
                    warning(
                        ui,
                        localized(
                            en,
                            "Exports may include sensitive information. Store them securely.",
                            "导出内容可能包含敏感信息，请妥善保管。",
                        ),
                    );
                });
            });
            if export_clicked && !pending_export_action {
                self.start_export(api);
            }
        } else {
            let mut changed_file = false;
            match self.import_view() {
                ImportView::Intro => {
                    import_intro(ui, en, inspect_enabled, pending_inspect, &mut changed_file);
                }
                ImportView::Review => {
                    pane_hint(
                        ui,
                        localized(
                            en,
                            "These configuration areas were detected in the selected file and are selected by default.",
                            "以下为文件中识别到的配置项，默认全选。",
                        ),
                    );
                    let status = self.import_status.clone();
                    let mut import_clicked = false;
                    let mut needs_confirmation = false;
                    if let Some(preview) = self.preview.as_mut() {
                        let detected_count =
                            preview.detected.iter().filter(|value| **value).count();
                        let selected_count = preview
                            .detected
                            .iter()
                            .zip(preview.selected.iter())
                            .filter(|(detected, selected)| **detected && **selected)
                            .count();
                        let summary = if en {
                            format!("{detected_count} detected · {selected_count} selected")
                        } else {
                            format!("识别到 {detected_count} 项 · 已选择 {selected_count} 项")
                        };
                        let mut replaces = [false; SECTIONS.len()];
                        field(ui, |ui| {
                            changed_file = SectionList {
                                available: &preview.detected,
                                selected: &mut preview.selected,
                                selection_disabled: busy,
                                change_busy: pending_inspect,
                                change_other_busy: other_busy
                                    || pending_import_action
                                    || pending_export_action,
                                english: en,
                                summary: &summary,
                                change_file: true,
                                selection_tool: true,
                            }
                            .show(ui);
                            for index in 0..SECTIONS.len() {
                                replaces[index] =
                                    preview.selected[index] && preview.replaces_draft[index];
                            }
                            needs_confirmation = replaces.iter().any(|value| *value);
                            if needs_confirmation {
                                let labels = section_labels(&replaces, en).join(" · ");
                                help_slot(ui, |ui| {
                                    warning(
                                        ui,
                                        &if en {
                                            format!(
                                                "Importing replaces unsaved changes in: {labels}"
                                            )
                                        } else {
                                            format!("导入会替换以下未保存的更改：{labels}")
                                        },
                                    );
                                });
                            }
                            action_row(ui, |ui| {
                                import_clicked = kit::Button::primary(localized(
                                    en,
                                    "Import selected",
                                    "导入所选项",
                                ))
                                .icon(&shadcn_egui::icons::lucide::UPLOAD)
                                .enabled(import_enabled && selected_count > 0)
                                .busy(pending_import_action)
                                .show(ui)
                                .clicked();
                                if let Some(status) = &status {
                                    status_label(ui, status);
                                }
                            });
                        });
                    }
                    if import_clicked && !pending_import_action {
                        if needs_confirmation {
                            self.confirming = true;
                        } else if let Some(preview) = self.preview.clone() {
                            self.start_import(api, &preview);
                        }
                    }
                }
                ImportView::Staged => {
                    if let Some(preview) = &self.preview {
                        let staged = preview.staged.unwrap_or([false; SECTIONS.len()]);
                        let selected_count = staged.iter().filter(|value| **value).count();
                        let fallback = if en {
                            format!("{selected_count} selected")
                        } else {
                            format!("已选择 {selected_count} 项")
                        };
                        let summary = self
                            .import_status
                            .as_ref()
                            .map_or(fallback.as_str(), |status| status.text.as_str());
                        let mut selected = staged;
                        changed_file = SectionList {
                            available: &staged,
                            selected: &mut selected,
                            selection_disabled: true,
                            change_busy: pending_inspect,
                            change_other_busy: other_busy
                                || pending_import_action
                                || pending_export_action,
                            english: en,
                            summary,
                            change_file: true,
                            selection_tool: false,
                        }
                        .show(ui);
                    }
                }
            }
            if changed_file {
                self.choose(ui.ctx(), None);
            }
        }
        self.show_confirmation(ui, api);
        false
    }
}

/// The pane's rhythm: sibling blocks of one pane sit this far apart, while the
/// rows inside one field stay tight.
const BLOCK_GAP: f32 = 14.;
const SECTION_BREAKPOINT: f32 = 580.;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ImportView {
    /// No package chosen yet: the file row is the only content.
    Intro,
    /// A chosen package is under review, one line per detected section.
    Review,
    /// The reviewed sections were staged; the pane reports that result.
    Staged,
}

impl Packages {
    fn import_view(&self) -> ImportView {
        match &self.preview {
            None => ImportView::Intro,
            Some(preview) if preview.staged.is_none() => ImportView::Review,
            Some(_) => ImportView::Staged,
        }
    }
}

fn pane_hint(ui: &mut egui::Ui, text: &str) {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .size(13.)
                .color(ui.tokens().muted_foreground),
        )
        .wrap(),
    );
}

fn field(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 2.;
        add(ui);
    });
}

fn action_row(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.;
        if ui.available_width() >= SECTION_BREAKPOINT {
            ui.add_space(142.);
        }
        add(ui);
    });
}

fn help_slot(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.;
        if ui.available_width() >= SECTION_BREAKPOINT {
            ui.add_space(142.);
        }
        add(ui);
    });
}

/// The chosen file slot: a read-only box that takes the row's leftover width,
/// exactly like the value cell it stands in for.
fn file_value_box(ui: &mut egui::Ui, text: &str, width: f32) {
    let (rect, _) = ui.allocate_exact_size(
        egui::Vec2::new(width, crate::form::INPUT_HEIGHT),
        egui::Sense::hover(),
    );
    ui.painter().add(egui::epaint::RectShape::new(
        rect,
        kit::radius(ui.ctx(), shadcn_egui::style::Rung::Md),
        ui.tokens().background,
        egui::Stroke::new(kit::hairline(ui.ctx()), ui.tokens().border),
        egui::StrokeKind::Inside,
    ));
    let mut inner = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::Vec2::new(8., 0.)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    inner.add(
        egui::Label::new(
            RichText::new(text)
                .size(13.)
                .color(ui.tokens().muted_foreground),
        )
        .truncate(),
    );
}

/// The import tab before a package is chosen: its file row and its hint share
/// one inset block, so the hint belongs to the row that explains it.
fn import_intro(
    ui: &mut egui::Ui,
    en: bool,
    choose_enabled: bool,
    pending: bool,
    changed_file: &mut bool,
) {
    egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: 12,
            right: 12,
            top: 0,
            bottom: 0,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.;
            let stacked = ui.available_width() < 360.;
            let label = localized(en, "Import file", "导入文件");
            if stacked {
                ui.label(label);
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.;
                if !stacked {
                    ui.add_space(8.);
                    ui.add_sized(
                        [128., 26.],
                        egui::Label::new(label).halign(egui::Align::Min),
                    );
                    ui.add_space(6.);
                }
                let choose = kit::Button::secondary(localized(en, "Choose file…", "选择文件…"))
                    .icon(&shadcn_egui::icons::lucide::FOLDER_OPEN)
                    .enabled(choose_enabled)
                    .busy(pending);
                let width = (ui.available_width() - choose.measured_width(ui) - 6.).max(0.);
                file_value_box(ui, localized(en, "No file selected", "未选择文件"), width);
                ui.add_space(6.);
                if choose.show(ui).clicked() && !pending {
                    *changed_file = true;
                }
            });
            pane_hint(
                ui,
                localized(
                    en,
                    "Choose a file to detect its importable configuration automatically.",
                    "选择文件后会自动识别可导入的配置项。",
                ),
            );
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(staged: Option<[bool; 7]>) -> ImportPreview {
        ImportPreview {
            token: "plan".into(),
            revision: 1,
            detected: [true; 7],
            selected: [true; 7],
            replaces_draft: [false; 7],
            staged,
        }
    }

    #[test]
    fn review_and_export_actions_fit_the_phone_without_losing_warnings() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        for language in ["en", "zh-Hans"] {
            api.snapshot = serde_json::json!({"language":language}).into();
            for width in [296., 351., 640.] {
                let mut packages = Packages::default();
                for page in 0..3 {
                    if page == 1 {
                        packages.preview = Some(preview(None));
                    }
                    let _ = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width, 800.),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            packages.show(ui, &mut api, false, page == 2);
                            assert!(
                                ui.min_rect().right() <= width + 1.,
                                "{language} {page} {width}: {:?}",
                                ui.min_rect()
                            );
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn replacing_a_draft_needs_an_explicit_decision_and_escape_cancels() {
        for (language, label, width) in [
            ("en", "Replace and import", 296.),
            ("zh-Hans", "覆盖并导入", 640.),
        ] {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            ctx.enable_accesskit();
            let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
            api.snapshot = json!({"language":language}).into();
            let mut preview = preview(None);
            preview.replaces_draft[0] = true;
            let mut packages = Packages {
                preview: Some(preview),
                confirming: true,
                ..Default::default()
            };
            for key in [None, Some(egui::Key::Enter), Some(egui::Key::Escape)] {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 600.),
                    )),
                    events: key
                        .map(|key| egui::Event::Key {
                            key,
                            pressed: true,
                            physical_key: None,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        })
                        .into_iter()
                        .collect(),
                    ..Default::default()
                };
                let output = ctx.run_ui(input, |ui| packages.show_confirmation(ui, &mut api));
                if key == Some(egui::Key::Enter) {
                    let tree = output.platform_output.accesskit_update.unwrap();
                    let (_, node) = tree
                        .nodes
                        .iter()
                        .find(|(_, node)| node.label() == Some(label))
                        .unwrap();
                    let bounds = node.bounds().unwrap();
                    assert!(bounds.x0 >= 0. && bounds.x1 <= f64::from(width));
                    assert_eq!(bounds.y1 - bounds.y0, f64::from(kit::ANSWER_HEIGHT));
                }
                assert_eq!(packages.confirming, key != Some(egui::Key::Escape));
                assert!(packages.pending.is_none());
                assert_eq!(packages.import_view(), ImportView::Review);
            }
        }
    }

    #[test]
    fn the_import_pane_drops_the_file_row_once_a_package_is_chosen() {
        let mut packages = Packages::default();
        assert_eq!(packages.import_view(), ImportView::Intro);
        packages.preview = Some(preview(None));
        assert_eq!(packages.import_view(), ImportView::Review);
        packages.preview = Some(preview(Some([true; 7])));
        assert_eq!(packages.import_view(), ImportView::Staged);
        packages.preview = None;
        assert_eq!(packages.import_view(), ImportView::Intro);
    }

    #[test]
    fn only_the_running_package_action_stays_enabled_and_busy() {
        let idle = package_action_state(None, false, false);
        assert!(!idle.busy);
        assert!(idle.inspect_enabled && idle.import_enabled && idle.export_enabled);

        for inspect in [
            package_action_state(Some(&Step::Upload), false, false),
            package_action_state(Some(&Step::Preview), false, false),
            package_action_state(None, true, false),
        ] {
            assert!(inspect.busy);
            assert!(inspect.inspect_enabled);
            assert!(!inspect.import_enabled && !inspect.export_enabled);
        }

        let importing = package_action_state(Some(&Step::Import), false, false);
        assert!(importing.busy && importing.import_enabled);
        assert!(!importing.inspect_enabled && !importing.export_enabled);

        for exporting in [
            package_action_state(Some(&Step::Destination(Vec::new())), false, false),
            package_action_state(Some(&Step::Export), false, false),
            package_action_state(Some(&Step::Download), false, false),
        ] {
            assert!(exporting.busy && exporting.export_enabled);
            assert!(!exporting.inspect_enabled && !exporting.import_enabled);
        }

        let other_busy = package_action_state(None, false, true);
        assert!(other_busy.busy);
        assert!(
            !other_busy.inspect_enabled && !other_busy.import_enabled && !other_busy.export_enabled
        );
    }
}
