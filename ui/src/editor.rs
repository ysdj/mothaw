use crate::Api;
use eframe::egui;
mod packages;

#[derive(Default)]
pub(crate) struct Editor {
    packages: packages::Packages,
}

impl Editor {
    pub fn data_management(&mut self, ui: &mut egui::Ui, api: &mut Api, exporting: bool) {
        let changed = api.snapshot["drafts"]["providers_models"]["dirty"] == true;
        crate::kit::scroll_body(ui, ("data-management", exporting), |ui| {
            self.packages.show(ui, api, changed, exporting);
        });
    }
}
