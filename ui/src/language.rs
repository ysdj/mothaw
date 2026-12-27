use crate::Api;
use eframe::egui;
use serde_json::json;

#[derive(Default)]
pub(crate) struct Language {
    original: String,
    choice: String,
    pending: Option<u64>,
    apply_after_refresh: bool,
}

impl Language {
    pub fn changed(&self) -> bool {
        self.choice != self.original
    }

    pub fn reset(&mut self) {
        self.choice = self.original.clone();
    }

    pub fn show(&mut self, ui: &mut egui::Ui, api: &mut Api, english: bool) {
        if let Some(id) = self.pending
            && let Some(result) = api.take(id)
        {
            self.pending = None;
            match result {
                Ok(_) => {
                    self.original = self.choice.clone();
                    self.apply_after_refresh = true;
                    api.refresh();
                }
                Err(error) => api.error(error),
            }
        }
        if self.apply_after_refresh
            && !api.loading
            && !api.committing
            && api.snapshot["drafts"]["language"]["dirty"] == true
        {
            self.apply_after_refresh = false;
            api.commit("language", true);
        }
        if !self.changed()
            && let Some(choice) = api.snapshot["language"].as_str()
        {
            self.original = choice.to_owned();
            self.choice = choice.to_owned();
        }
        if self.choice.is_empty() {
            ui.label(if english {
                "Loading language settings…"
            } else {
                "正在读取语言设置…"
            });
            return;
        }
        let label = match self.choice.as_str() {
            "en" => "English",
            "zh-Hans" => "简体中文",
            _ => {
                if english {
                    "Automatic"
                } else {
                    "自动"
                }
            }
        };
        ui.add_enabled_ui(
            self.pending.is_none() && !api.loading && !api.committing,
            |ui| {
                ui.spacing_mut().interact_size.y = 26.;
                crate::style_picker(ui);
                egui::ComboBox::from_id_salt("language-choice")
                    .selected_text(label)
                    .width(160.)
                    .icon(crate::providers::native_picker_icon)
                    .show_ui(ui, |ui| {
                        for (value, en_label, zh_label) in [
                            ("system", "Automatic", "自动"),
                            ("en", "English", "English"),
                            ("zh-Hans", "简体中文", "简体中文"),
                        ] {
                            if ui
                                .selectable_value(
                                    &mut self.choice,
                                    value.to_owned(),
                                    if english { en_label } else { zh_label },
                                )
                                .clicked()
                                && self.choice != self.original
                            {
                                self.pending = Some(api.dispatch(
                                    "language",
                                    "set",
                                    json!({"language": self.choice}),
                                ));
                            }
                        }
                    });
            },
        );
    }
}
