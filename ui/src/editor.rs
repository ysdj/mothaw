use crate::Api;
use crate::theme::ThemeTokens;
use eframe::egui;
mod packages;

#[derive(Default)]
pub(crate) struct Editor {
    packages: packages::Packages,
}

impl Editor {
    pub fn data_management(&mut self, ui: &mut egui::Ui, api: &mut Api, exporting: bool) {
        let changed = api.snapshot["drafts"]["providers_models"]["dirty"] == true;
        // The tab names the pane; only its body scrolls.
        crate::scroll::PersistentVertical::new()
            .id_salt(("data-management", exporting))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::NONE
                    .fill(ui.tokens().background)
                    .inner_margin(egui::Margin {
                        left: 24,
                        right: 24,
                        top: 16,
                        bottom: 24,
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        self.packages.show(ui, api, changed, exporting);
                    });
            });
    }
}
