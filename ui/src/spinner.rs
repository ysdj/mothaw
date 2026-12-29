use eframe::egui::{self, Color32, Pos2, Rect, Response, Ui, Vec2};
use shadcn_egui::{components::icon_atom::IconAtom, icons::lucide::LOADER_CIRCLE};

pub const SIZE: f32 = 16.;
pub const GAP: f32 = 6.;

pub struct Spinner(pub f32);

impl egui::Widget for Spinner {
    fn ui(self, ui: &mut Ui) -> Response {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(self.0), egui::Sense::hover());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::ProgressIndicator, true, "Loading")
        });
        paint(ui, rect.center(), self.0, ui.visuals().text_color());
        response
    }
}

pub fn show(ui: &mut Ui) -> Response {
    ui.add(Spinner(SIZE))
}

pub fn paint(ui: &Ui, center: Pos2, side: f32, ink: Color32) {
    let rect = Rect::from_center_size(center, Vec2::splat(side));
    if !ui.is_rect_visible(rect) {
        return;
    }
    // One turn every 33 ms keeps the glyph smooth without pinning the event
    // loop to the display refresh rate for the whole time a spinner is up.
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(33));
    let angle = ui.input(|i| i.time.fract() as f32) * std::f32::consts::TAU;
    // shadcn-egui 0.7 exposes the Lucide glyph as a rotatable image atom.
    let atom = egui::Atom::from(IconAtom::new(LOADER_CIRCLE).size(side).tint(ink));
    if let egui::AtomKind::Image(image) = atom.kind {
        image.rotate(angle, Vec2::splat(0.5)).paint_at(ui, rect);
    }
}
