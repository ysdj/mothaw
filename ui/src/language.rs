use crate::Api;
use eframe::egui;

pub(crate) fn show(ui: &mut egui::Ui, api: &mut Api, english: bool) {
    let Some(original) = api.language_choice() else {
        return;
    };
    let options = ["system", "en", "zh-Hans"];
    let labels = if english {
        ["Automatic", "English", "简体中文"]
    } else {
        ["自动", "English", "简体中文"]
    };
    let mut selected = options
        .iter()
        .position(|option| *option == original)
        .unwrap_or(options.len());
    if ui
        .add(shadcn_egui::components::select::Select::new(
            "language-choice",
            &mut selected,
            &labels,
        ))
        .changed()
        && let Some(choice) = options.get(selected)
        && api.language_choice() != Some(*choice)
    {
        api.set_language(choice);
    }
}
