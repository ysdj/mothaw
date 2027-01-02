use crate::theme::ThemeTokens;
use crate::{SemiboldText, record_child_viewport};
use eframe::egui::{self, Context, Margin, Ui, Vec2, ViewportClass, ViewportId};

pub(crate) fn web_dialog_bounds(ctx: &Context) -> Vec2 {
    let padding = if crate::mobile::active(ctx) {
        // Border, inner margin, header and gap, plus clearance from the viewport edge.
        Vec2::new(22., 72.)
    } else {
        Vec2::new(48., 96.)
    };
    (ctx.content_rect().size() - padding).max(Vec2::splat(64.))
}

pub(crate) fn web_dialog<T>(
    ctx: &Context,
    id: egui::Id,
    title: &str,
    size: Vec2,
    body: impl FnOnce(&mut Ui) -> T,
) -> (T, bool) {
    let tokens = ctx.tokens();
    let bounds = web_dialog_bounds(ctx);
    let mobile = crate::mobile::active(ctx);
    let header_height = if mobile { crate::mobile::TARGET } else { 32. };
    let mut close = false;
    let response = egui::Modal::new(id)
        .frame(
            egui::Frame::NONE
                .fill(tokens.background)
                .inner_margin(if mobile { 8 } else { 12 })
                .corner_radius(8)
                .stroke(egui::Stroke::new(1_f32, tokens.border)),
        )
        .show(ctx, |ui| {
            let body_size = size.min(bounds);
            ui.set_width(body_size.x);
            let (header, _) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), header_height),
                egui::Sense::hover(),
            );
            {
                let rect = egui::Rect::from_center_size(
                    header.right_center() - Vec2::new(header_height / 2., 0.),
                    Vec2::splat(header_height),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_max(
                            header.min,
                            rect.left_bottom() - Vec2::new(6., 0.),
                        ))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(title).size(16.).semibold())
                                .truncate(),
                        );
                    },
                );
                close = crate::kit::tool_at(
                    ui,
                    rect,
                    id.with("close"),
                    &shadcn_egui::icons::lucide::X,
                    if crate::form::english(ctx) {
                        "Close"
                    } else {
                        "关闭"
                    },
                    true,
                )
                .clicked();
            }
            let content =
                egui::Rect::from_min_size(header.left_bottom() + Vec2::new(0., 6.), body_size);
            ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
                egui::ScrollArea::both()
                    .max_height(body_size.y)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_max_size(body_size);
                        body(ui)
                    })
                    .inner
            })
            .inner
        });
    // The centered Area anchors using the previous pass's size.
    if response
        .response
        .rect
        .center()
        .distance(ctx.content_rect().center())
        > 1.
    {
        ctx.request_discard("recenter resized dialog");
    }
    let closed = close || response.should_close();
    (response.inner, closed)
}

pub(crate) struct ChildViewport {
    id_salt: &'static str,
    window_id: &'static str,
    pub(crate) title: String,
    pub(crate) inner_size: [f32; 2],
    pub(crate) min_inner_size: [f32; 2],
    pub(crate) max_inner_size: Option<[f32; 2]>,
    pub(crate) resizable: bool,
    pub(crate) margin: [i8; 2],
}

pub(crate) fn native_child_viewport(
    title: &str,
    inner_size: Vec2,
    min_inner_size: Vec2,
    resizable: bool,
) -> egui::ViewportBuilder {
    let builder = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(inner_size)
        .with_min_inner_size(min_inner_size)
        .with_resizable(resizable);
    #[cfg(target_os = "macos")]
    {
        builder
            .with_fullsize_content_view(false)
            .with_title_shown(true)
            .with_titlebar_shown(true)
            .with_transparent(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        builder
    }
}

impl ChildViewport {
    pub(crate) fn new(
        id_salt: &'static str,
        window_id: &'static str,
        title: impl Into<String>,
        inner_size: [f32; 2],
        min_inner_size: [f32; 2],
        resizable: bool,
    ) -> Self {
        Self {
            id_salt,
            window_id,
            title: title.into(),
            inner_size,
            min_inner_size,
            max_inner_size: None,
            resizable,
            margin: [0, 0],
        }
    }

    /// Show the surface and report whether its window asked to close.
    pub(crate) fn show<T>(
        &self,
        ctx: &Context,
        mut body: impl FnMut(&mut Ui, bool) -> T,
    ) -> (T, bool) {
        if ctx.embed_viewports() {
            return web_dialog(
                ctx,
                egui::Id::new(self.window_id),
                &self.title,
                self.inner_size.into(),
                |ui| body(ui, false),
            );
        }
        let viewport_id = ViewportId::from_hash_of((self.id_salt, self.window_id));
        let mut builder = native_child_viewport(
            &self.title,
            Vec2::from(self.inner_size),
            Vec2::from(self.min_inner_size),
            self.resizable,
        );
        if let Some(maximum) = self.max_inner_size {
            builder = builder.with_max_inner_size(Vec2::from(maximum));
        }
        let mut open = true;
        let mut native_close = false;
        let mut result = None;
        ctx.show_viewport_immediate(viewport_id, builder, |ctx, class| {
            let native = class == ViewportClass::Immediate;
            let viewport_close = native && ctx.input(|input| input.viewport().close_requested());
            if native {
                record_child_viewport(ctx, viewport_id);
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::NONE
                            .fill(ctx.tokens().background)
                            .inner_margin(Margin::symmetric(self.margin[0], self.margin[1])),
                    )
                    .show(ctx, |ui| {
                        result = Some(body(ui, true));
                    });
            } else {
                let (value, closed) = web_dialog(
                    ctx,
                    egui::Id::new(self.window_id),
                    &self.title,
                    self.inner_size.into(),
                    |ui| body(ui, false),
                );
                open = !closed;
                result = Some(value);
            }
            if viewport_close {
                native_close = true;
            }
        });
        (
            result.expect("child viewport body must run exactly once"),
            native_close || !open,
        )
    }
}
