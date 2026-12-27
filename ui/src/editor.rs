use crate::Api;
use crate::SemiboldText;
use crate::theme::ThemeTokens;
use eframe::egui;
mod packages;

#[derive(Default)]
pub(crate) struct Editor {
    packages: packages::Packages,
}

impl Editor {
    pub fn data_management(&mut self, ui: &mut egui::Ui, api: &mut Api, exporting: bool) {
        let en = api.english();
        let tab = match (exporting, en) {
            (false, true) => "Import",
            (false, false) => "导入",
            (true, true) => "Export",
            (true, false) => "导出",
        };
        detail_header(ui, tab);
        let changed = api.snapshot["drafts"]["providers_models"]["dirty"] == true;
        // The band above names the tab and stays put; only the pane body
        // scrolls, as it does in the original.
        crate::scroll::PersistentVertical::new()
            .id_salt(("data-management", exporting))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::NONE
                    .fill(ui.tokens().background)
                    .inner_margin(egui::Margin {
                        left: 24,
                        right: 24,
                        top: 0,
                        bottom: 24,
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        self.packages.show(ui, api, changed, exporting);
                    });
            });
    }
}

/// The detail band that names the selected tab, matching the shared settings
/// header: the title lives in the band, so the pane body opens on its content.
fn detail_header(ui: &mut egui::Ui, title: &str) {
    egui::Frame::NONE
        .fill(ui.tokens().background)
        .inner_margin(egui::Margin {
            left: 24,
            right: 24,
            top: 16,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(egui::Label::new(egui::RichText::new(title).size(13.).semibold()).truncate());
        });
}
