use crate::Api;
use eframe::egui;

pub(crate) fn show(ui: &mut egui::Ui, api: &mut Api, english: bool) {
    let Some(original) = api.language_choice() else {
        return;
    };
    let mut choice = original.to_owned();
    let label = match choice.as_str() {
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
    ui.scope(|ui| {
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
                            &mut choice,
                            value.to_owned(),
                            if english { en_label } else { zh_label },
                        )
                        .clicked()
                        && api.language_choice() != Some(choice.as_str())
                    {
                        api.set_language(&choice);
                    }
                }
            });
    });
}
