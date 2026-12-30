use super::{Api, Value, egui, json};
use crate::SemiboldText;
use crate::providers::viewport::ChildViewport;
use crate::settings::{DecisionResult, decision_buttons, show_decision_viewport};
use crate::theme::ThemeTokens;

const DOMAIN: &str = "providers_models";
fn t(english: bool, zh: &'static str, en: &'static str) -> &'static str {
    if english { en } else { zh }
}

#[derive(Default)]
struct Save {
    pending: Option<u64>,
    error: Option<String>,
}

pub(super) struct Editor {
    form: PublicEditor,
}

impl Editor {
    pub(super) fn public(name: &str) -> Self {
        Self {
            form: PublicEditor::new(name),
        }
    }

    pub(super) fn poll(&mut self, api: &mut Api) -> bool {
        let Some(id) = self.form.save.pending else {
            return false;
        };
        let Some(reply) = api.take(id) else {
            return false;
        };
        self.form.save.pending = None;
        match reply {
            Err(message) => self.form.save.error = Some(message),
            Ok(_) => {
                api.notice(if api.english() {
                    "Changes applied."
                } else {
                    "更改已生效。"
                });
                return true;
            }
        }
        false
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, api: &mut Api) -> bool {
        let english = api.english();
        let busy = self.form.save.pending.is_some();
        let mut close = false;
        let mut viewport = ChildViewport::new(
            "provider-editor-form",
            "provider-editor",
            t(english, "编辑公开模型", "Edit public model"),
            [420., 380.],
            [360., 260.],
            true,
        );
        viewport.margin = [14, 12];
        let ((), viewport_closed) = viewport.show(ctx, |ui, _| {
            ui.add_enabled_ui(!busy, |ui| self.form.show(ui, english));
            if let Some(message) = self.form.save.error.as_deref() {
                ui.colored_label(ui.tokens().destructive, message);
            }
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if busy {
                    crate::spinner::show(ui);
                    ui.label(t(english, "正在保存…", "Saving…"));
                    return;
                }
                use shadcn_egui::components::button::{Button, ButtonVariant};
                if ui
                    .add(Button::new(t(english, "关闭", "Close")).variant(ButtonVariant::Outline))
                    .clicked()
                {
                    close = true;
                }
                if ui
                    .add(Button::new(t(english, "保存并关闭", "Save and close")))
                    .clicked()
                {
                    self.form.save.error = None;
                    match self.form.submit(api) {
                        Ok(id) => self.form.save.pending = Some(id),
                        Err(message) => self.form.save.error = Some(message.into()),
                    }
                }
            });
        });
        !close && !viewport_closed
    }
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    crate::form::field(ui, label, false, |ui| {
        crate::settings::native_text_field(ui, label, value, ui.available_width(), true, hint);
    });
}

pub(super) struct PublicEditor {
    original: String,
    name: String,
    context: String,
    save: Save,
}
impl PublicEditor {
    pub(super) fn new(name: &str) -> Self {
        Self {
            original: name.into(),
            name: name.into(),
            context: String::new(),
            save: Save::default(),
        }
    }
    fn show(&mut self, ui: &mut egui::Ui, english: bool) {
        field(
            ui,
            t(english, "公开名称", "Public name"),
            &mut self.name,
            t(english, "保留大小写", "Case-sensitive"),
        );
        field(
            ui,
            t(english, "统一上下文窗口", "Context window"),
            &mut self.context,
            t(
                english,
                "留空保留各线路原值",
                "Leave empty to keep each route's value",
            ),
        );
        ui.small(t(english, "更改会应用到同名的全部线路。重命名将同步更新回退引用。", "Changes apply to every route with this name. Renaming also updates fallback references."));
    }
    fn submit(&self, api: &mut Api) -> Result<u64, &'static str> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(t(api.english(), "请填写公开名称。", "Enter a public name."));
        }
        let mut payload = json!({"public_model":self.original,"new_name":name});
        if !self.context.trim().is_empty() {
            payload["max_input_tokens"] = context(&self.context, api.english())?;
        }
        Ok(api.dispatch(DOMAIN, "public.model_patch", payload))
    }
}

fn context(value: &str, english: bool) -> Result<Value, &'static str> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .map(Value::from)
        .ok_or(t(
            english,
            "上下文窗口须为正整数。",
            "The context window must be a positive integer.",
        ))
}

pub(super) struct Confirm {
    title: Option<String>,
    prompt: String,
    confirm_label: Option<String>,
    cancel_label: Option<String>,
    destructive: Option<bool>,
    domain: &'static str,
    pub(super) action: &'static str,
    payload: Value,
}
impl Confirm {
    #[cfg(test)]
    pub(super) fn action_payload(&self) -> (&'static str, &Value) {
        (self.action, &self.payload)
    }

    #[cfg(test)]
    pub(super) fn copy(&self) -> (Option<&str>, &str) {
        (self.title.as_deref(), &self.prompt)
    }

    pub(super) fn new(prompt: String, action: &'static str, payload: Value) -> Self {
        Self {
            title: None,
            prompt,
            confirm_label: None,
            cancel_label: None,
            destructive: None,
            domain: DOMAIN,
            action,
            payload,
        }
    }

    pub(super) fn relay_details(
        title: String,
        message: String,
        confirm_label: String,
        destructive: bool,
        action: &'static str,
        payload: Value,
    ) -> Self {
        Self {
            title: Some(title),
            prompt: message,
            confirm_label: Some(confirm_label),
            cancel_label: None,
            destructive: Some(destructive),
            domain: "relay_accounts",
            action,
            payload,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn with_details(
        title: String,
        message: String,
        confirm_label: String,
        cancel_label: String,
        destructive: bool,
        action: &'static str,
        payload: Value,
    ) -> Self {
        Self {
            title: Some(title),
            prompt: message,
            confirm_label: Some(confirm_label),
            cancel_label: Some(cancel_label),
            destructive: Some(destructive),
            domain: DOMAIN,
            action,
            payload,
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, api: &mut Api) -> (bool, Option<u64>) {
        let english = api.english();
        let destructive = self
            .destructive
            .unwrap_or_else(|| self.action.contains("delete") || self.action.contains("remove"));
        let title = self.title.clone().unwrap_or_else(|| {
            let (zh, en) = match self.action {
                "model.delete" => ("删除路由?", "Delete route?"),
                "public.model_delete" => ("删除公开模型?", "Delete public model?"),
                "provider.delete" | "service_provider.delete" => {
                    ("删除供应商?", "Delete provider?")
                }
                "provider.key_delete" => ("删除密钥?", "Delete API key?"),
                _ => ("确认删除", "Confirm deletion"),
            };
            if english { en } else { zh }.to_owned()
        });
        let confirm_label = self.confirm_label.clone().unwrap_or_else(|| {
            if destructive {
                t(english, "删除", "Delete")
            } else {
                t(english, "确认", "Confirm")
            }
            .to_owned()
        });
        let cancel_label = self
            .cancel_label
            .clone()
            .unwrap_or_else(|| t(english, "取消", "Cancel").to_owned());
        let size = confirmation_panel_size(ctx, &title, &self.prompt);
        let message = self.prompt.clone();
        let result = show_decision_viewport(
            ctx,
            "provider-confirm",
            egui::Id::new("provider-confirm"),
            &title,
            size,
            |ui, native| {
                if native {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&title).size(13.).semibold()).wrap(),
                    );
                    ui.add_space(11.);
                }
                if !message.is_empty() {
                    ui.add(egui::Label::new(egui::RichText::new(&message).size(13.)).wrap());
                    ui.add_space(11.);
                }
                let answer = decision_buttons(ui, &cancel_label, &confirm_label, !destructive);
                if answer == DecisionResult::Open
                    && ui.input(|input| input.key_pressed(egui::Key::Enter))
                {
                    DecisionResult::Confirm
                } else {
                    answer
                }
            },
        );
        match result {
            DecisionResult::Confirm => (
                false,
                Some(api.dispatch(self.domain, self.action, self.payload.take())),
            ),
            DecisionResult::Cancel => (false, None),
            DecisionResult::Open => (true, None),
        }
    }
}

/// Size the provider decision panel the way AppKit's alert panel does: a
/// 220..380 pt text column with 20 pt insets, and a height fit to its wrapped
/// title and message.  Heights are measured with the same egui font that draws
/// the panel, so long confirmation bodies cannot overflow the borderless child.
fn confirmation_panel_size(ctx: &egui::Context, title: &str, message: &str) -> egui::Vec2 {
    const INSET: f32 = 20.;
    const GAP: f32 = 11.;
    const ANSWER_HEIGHT: f32 = 28.;
    const MIN_TEXT_WIDTH: f32 = 220.;
    const MAX_TEXT_WIDTH: f32 = 380.;
    const MAX_TITLE_HEIGHT: f32 = 44.;
    const MAX_MESSAGE_HEIGHT: f32 = 240.;
    let title_font = crate::semibold_font(crate::UI_FONT_SIZE);
    let body_font = egui::FontId::proportional(13.);
    let title_width = longest_line_width(ctx, title, &title_font);
    let message_width = longest_line_width(ctx, message, &body_font);
    let text_width = title_width
        .max(message_width)
        .max(MIN_TEXT_WIDTH)
        .min(MAX_TEXT_WIDTH)
        .ceil();
    let title_height = wrapped_height(ctx, title, &title_font, text_width).min(MAX_TITLE_HEIGHT);
    let message_height = if message.is_empty() {
        0.
    } else {
        GAP + wrapped_height(ctx, message, &body_font, text_width).min(MAX_MESSAGE_HEIGHT)
    };
    let height = INSET * 2. + title_height + message_height + GAP + ANSWER_HEIGHT;
    egui::Vec2::new(text_width + INSET * 2., height.ceil())
}

fn longest_line_width(ctx: &egui::Context, text: &str, font: &egui::FontId) -> f32 {
    let ink = ctx.tokens().foreground;
    ctx.fonts_mut(|fonts| {
        text.split('\n')
            .map(|line| {
                let job =
                    egui::text::LayoutJob::simple_singleline(line.to_owned(), font.clone(), ink);
                fonts.layout_job(job).size().x
            })
            .fold(0., f32::max)
    })
}

fn wrapped_height(ctx: &egui::Context, text: &str, font: &egui::FontId, width: f32) -> f32 {
    if text.is_empty() {
        return 0.;
    }
    let ink = ctx.tokens().foreground;
    ctx.fonts_mut(|fonts| {
        let job = egui::text::LayoutJob::simple(text.to_owned(), font.clone(), ink, width);
        fonts.layout_job(job).size().y
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured_context() -> egui::Context {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |_| {});
        });
        ctx
    }

    #[test]
    fn confirmation_panel_clamps_width_and_grows_for_wrapped_message() {
        let ctx = measured_context();
        let short = confirmation_panel_size(&ctx, "Delete route?", "tiny");
        assert_eq!(short.x, 260.);
        let long_message = "route detail ".repeat(80);
        let long = confirmation_panel_size(&ctx, "Delete route?", &long_message);
        assert!(long.x <= 420. && long.x >= 260.);
        assert!(long.y > short.y);
        assert!(long.y <= 44. + 240. + 11. + 28. + 40.);
        let wide = confirmation_panel_size(&ctx, &"W".repeat(120), "");
        assert_eq!(wide.x, 420.);
    }
}
