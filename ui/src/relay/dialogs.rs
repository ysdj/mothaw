use super::{Request, text};
use crate::providers::viewport::ChildViewport;
use crate::theme::ThemeTokens;
use eframe::egui::{self, Ui};
use serde_json::Value;

pub(super) enum Dialog {
    Login {
        identity: Value,
        username: String,
        password: String,
        remember: bool,
    },
}

fn should_close(viewport_closed: bool, cancel: bool, busy: bool, escape: bool) -> bool {
    !busy && (viewport_closed || cancel || escape)
}

#[cfg(test)]
mod tests {
    use super::should_close;

    #[test]
    fn login_dialog_closes_only_for_an_unblocked_close_action() {
        for (closed, cancel, busy, escape, expected) in [
            (false, false, false, false, false),
            (false, false, false, true, true),
            (false, true, false, false, true),
            (true, false, false, false, true),
            (false, false, true, false, false),
            (false, true, true, false, false),
            (false, false, true, true, false),
            (true, false, true, false, false),
        ] {
            assert_eq!(should_close(closed, cancel, busy, escape), expected);
        }
    }
}

impl Dialog {
    pub(super) fn login_pending(payload: Value) -> Self {
        let username = text(&payload["username"]).to_owned();
        let remember = payload["remember_password"] == true;
        Self::Login {
            identity: payload,
            username,
            password: String::new(),
            remember,
        }
    }
    fn title(&self, english: bool) -> String {
        let Self::Login { identity, .. } = self;
        let label = text(&identity["label"]);
        if label.is_empty() {
            if english { "Sign in" } else { "登录" }.to_owned()
        } else {
            format!("{} {label}", if english { "Sign in to" } else { "登录" })
        }
    }
    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        dirty: bool,
        busy: bool,
        error: Option<&str>,
        english: bool,
        request: &mut Request,
    ) -> bool {
        let mut cancel = false;
        let mut escape = false;
        let title = self.title(english);
        let width = 400.;
        let height = 420.;
        let mut viewport = ChildViewport::new(
            "relay-dialog",
            "relay-dialog",
            title,
            [width, height],
            [360., 260.],
            true,
        );
        viewport.margin = [16, 14];
        let ((), viewport_closed) = viewport.show(ctx, |ui, native| {
            if native && busy && ui.ctx().input(|input| input.viewport().close_requested()) {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            if !busy
                && !egui::Popup::is_any_open(ui.ctx())
                && ui.input(|input| input.key_pressed(egui::Key::Escape))
            {
                escape = true;
            }
            crate::scroll::PersistentVertical::new()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add_enabled_ui(!busy, |ui| {
                        let valid = self.fields(ui, english);
                        if let Some(error) = error {
                            ui.colored_label(ui.tokens().destructive, error);
                        }
                        if dirty {
                            ui.colored_label(
                                ui.tokens().destructive,
                                if english {
                                    "Please apply or reload relay changes first."
                                } else {
                                    "请先应用或重载中转站更改。"
                                },
                            );
                        }
                        let submit = if english { "Sign In" } else { "登录" };
                        let cancel_label = if english { "Cancel" } else { "取消" };
                        ui.add_space(10.);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if crate::kit::Button::primary(submit)
                                .enabled(valid && !dirty && !busy)
                                .busy(busy)
                                .show(ui)
                                .clicked()
                            {
                                *request = self.submit();
                            }
                            ui.add_space(6.);
                            cancel = crate::kit::Button::secondary(cancel_label)
                                .enabled(!busy)
                                .show(ui)
                                .clicked();
                        });
                    });
                    if busy {
                        crate::spinner::show(ui);
                    }
                });
        });
        should_close(viewport_closed, cancel, busy, escape)
    }

    fn fields(&mut self, ui: &mut Ui, english: bool) -> bool {
        let user_label = |sub: bool| {
            if sub {
                if english { "Email" } else { "邮箱" }
            } else if english {
                "Username"
            } else {
                "用户名"
            }
        };
        let field = |ui: &mut Ui, title: &str, id: &'static str, value: &mut String| {
            ui.label(title);
            crate::settings::native_text_field(
                ui,
                id,
                value,
                ui.available_width(),
                ui.is_enabled(),
                "",
            );
        };
        match self {
            Self::Login {
                identity,
                username,
                password,
                remember,
            } => {
                ui.add(
                    egui::Label::new(
                        if english {
                            "Sign in with the relay station's own account and password. Use the email address when the station asks for one; if it asks for a verification code or a third-party sign-in, finish it in the desktop app."
                        } else {
                            "在这个页面用中转站的账号和密码登录。站点要求邮箱时请填写邮箱；要求验证码或第三方登录时，请在桌面应用里完成。"
                        },
                    )
                    .wrap(),
                );
                ui.horizontal(|ui| {
                    ui.label(if english { "Station" } else { "站点" });
                    ui.weak(text(&identity["origin"]));
                });
                field(
                    ui,
                    user_label(identity["type"] == "sub2api"),
                    "relay-login-username",
                    username,
                );
                ui.label(if english { "Password" } else { "密码" });
                crate::settings::secret_text_field(
                    ui,
                    "relay-login-password",
                    password,
                    ui.available_width(),
                    ui.is_enabled(),
                    "",
                );
                crate::providers::native_checkbox(
                    ui,
                    remember,
                    if english {
                        "Remember password"
                    } else {
                        "记住密码"
                    },
                    ui.is_enabled(),
                );
                ui.add(
                    egui::Label::new(if english {
                        "Remembering it restores the sign-in the next time this page opens."
                    } else {
                        "记住后，本页下次进入会自动恢复登录。"
                    })
                    .wrap(),
                );
                !username.trim().is_empty() && !password.is_empty()
            }
        }
    }
    fn submit(&mut self) -> Request {
        let Self::Login {
            identity,
            username,
            password,
            remember,
        } = self;
        let mut data = identity.clone();
        data["username"] = username.trim().into();
        data["password"] = std::mem::take(password).into();
        data["remember_password"] = (*remember).into();
        Some(("login", data))
    }
}
