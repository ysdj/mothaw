use eframe::egui::{self, Context, Ui, Vec2};

pub(crate) const TARGET: f32 = 44.;
const BREAKPOINT: f32 = 760.;
fn web_id() -> egui::Id {
    egui::Id::new("mobile-web-layout")
}

pub(crate) fn set_web(ctx: &Context, web: bool) {
    if ctx
        .data(|data| data.get_temp::<bool>(web_id()))
        .unwrap_or(false)
        != web
    {
        ctx.data_mut(|data| data.insert_temp(web_id(), web));
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn detect_touch(ctx: &Context) {
    let coarse = web_sys::window()
        .and_then(|window| window.match_media("(pointer: coarse)").ok().flatten())
        .is_some_and(|query| query.matches());
    ctx.data_mut(|data| data.insert_temp(egui::Id::new("web-coarse-pointer"), coarse));
}

pub(crate) fn active(ctx: &Context) -> bool {
    let viewport = ctx.content_rect();
    ctx.data(|data| {
        data.get_temp::<bool>(web_id()).unwrap_or(false)
            && compact(viewport.size(), || {
                data.get_temp::<bool>(egui::Id::new("web-coarse-pointer"))
                    .unwrap_or(false)
            })
    })
}

fn compact(size: Vec2, coarse: impl FnOnce() -> bool) -> bool {
    size.x < BREAKPOINT || (size.x <= 1024. && size.y < 520. && coarse())
}

#[cfg(test)]
#[test]
fn mobile_layout_stays_active_when_a_phone_rotates() {
    assert!(compact(egui::vec2(390., 844.), || true));
    assert!(compact(egui::vec2(844., 390.), || true));
    assert!(!compact(egui::vec2(844., 390.), || false));
    assert!(!compact(egui::vec2(1024., 768.), || true));
}

pub(crate) fn tabs(ui: &mut Ui, id: &str, selected: &mut usize, labels: &[&str]) {
    egui::ScrollArea::horizontal()
        .id_salt(id)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                for (index, label) in labels.iter().enumerate() {
                    let response = ui.add(
                        egui::Button::selectable(index == *selected, *label)
                            .min_size(Vec2::splat(TARGET))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    if response.clicked() {
                        *selected = index;
                        response.scroll_to_me(Some(egui::Align::Center));
                    }
                }
            });
        });
}
