use base64::{Engine, engine::general_purpose::STANDARD};
use eframe::egui::{self, ViewportCommand};
use std::sync::mpsc;
#[cfg(target_os = "macos")]
use tray_icon::menu::{
    AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu,
    accelerator::{Accelerator, Code, Modifiers},
};
#[cfg(target_os = "windows")]
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub(crate) const ACTION_DATA_KEY: &str = "young-router-tray-action";

// The original macOS status item is a monochrome template image. Keeping the
// same artwork here makes the menu-bar glyph match Young Router 1 on both
// light and dark menu bars instead of drawing a second, unrelated icon.
const STATUS_ICON_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAACgAAAAoCAYAAACM/rhtAAABaElEQVR42mNgGAWjYBSMggEFRkC8DYjfA/EDIG4FYk4yzeIA4iYgvgfEH4B4FxCbU+I4QyB+A8T/0fAyIGYk0SyQ+oVYzAJ53IxcB27HYiAM25Nolg0Q/8Nh1j5yHfgRjwPLSDSrBI9ZX8l14Es8hhaSaFY+HrPekOvAmXgMfQ7E8USkRUaouud4zJpFrgPFgfgiHoNBeDIQs+PQzwbEEwnoPw/EYpTkZGEgrgDilVCfdgLxZzRLVkKLEPQiZQWaus9Q/TOAeDkQlwKxEC3KRj0gPodm+QIgZoLKg+j5aPIg9fr0LMAFgXgDmiPyoXK5aOKboOrpDkDRuAPJIaBiyR1aS8DEdlFQ81AFgNLoDSQHfUNi3wJikcFQXwfhyKGhg6VBAcoUZ9EcdwGImQdTq6cezYFNg61Z5o/mwMDB5kA7Cls7NAe2aA60G3XgqANHHTjqwBHmQGto7wyGbUbHPEbBKBgFQwQAAFjiwFzGnw1dAAAAAElFTkSuQmCC";

fn icon() -> Result<Icon, String> {
    let bytes = STANDARD
        .decode(STATUS_ICON_PNG)
        .map_err(|error| error.to_string())?;
    let image = image::load_from_memory(&bytes)
        .map_err(|error| error.to_string())?
        .into_rgba8();
    Icon::from_rgba(image.as_raw().clone(), image.width(), image.height())
        .map_err(|error| error.to_string())
}

pub(crate) struct Tray {
    icon: TrayIcon,
    icon_events: mpsc::Receiver<TrayIconEvent>,
    menu_events: mpsc::Receiver<MenuEvent>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    actions: Vec<(String, MenuItem)>,
    #[cfg(target_os = "macos")]
    app_menu: Submenu,
    #[cfg(target_os = "macos")]
    edit_menu: Submenu,
    #[cfg(target_os = "macos")]
    edit_items: [PredefinedMenuItem; 6],
    #[cfg(target_os = "macos")]
    standard_menus: [Submenu; 4],
    #[cfg(target_os = "macos")]
    standard_items: Vec<(String, MenuItem)>,
    #[cfg(target_os = "macos")]
    standard_predefined: Vec<(String, PredefinedMenuItem)>,
    #[cfg(target_os = "macos")]
    about: PredefinedMenuItem,
    #[cfg(target_os = "windows")]
    quit: MenuItem,
    english: bool,
    quitting: bool,
}

impl Tray {
    pub fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    pub fn new(ctx: &egui::Context, english: bool) -> Result<Self, String> {
        let icon = icon()?;
        let (icon_tx, icon_events) = mpsc::channel();
        let icon_ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                let _ = icon_tx.send(event);
                icon_ctx.request_repaint();
            }
        }));
        let (menu_tx, menu_events) = mpsc::channel();
        let menu_ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event| {
            let _ = menu_tx.send(event);
            menu_ctx.request_repaint();
        }));
        #[cfg(target_os = "macos")]
        {
            let label = |en, zh| if english { en } else { zh };
            let about = PredefinedMenuItem::about(
                Some(label("About Young Router", "关于漾路由")),
                Some(AboutMetadata {
                    name: Some(label("Young Router", "漾路由").into()),
                    version: Some(env!("CARGO_PKG_VERSION").into()),
                    ..Default::default()
                }),
            );
            let preferences = MenuItem::with_id(
                "open-codex-settings",
                label("Settings…", "设置…"),
                true,
                Some(Accelerator::new(Some(Modifiers::SUPER), Code::Comma)),
            );
            let data = MenuItem::with_id(
                "open-data-management",
                label("Data Management", "数据管理"),
                true,
                Some(Accelerator::new(
                    Some(Modifiers::SUPER | Modifiers::SHIFT),
                    Code::KeyD,
                )),
            );
            let reload = MenuItem::with_id(
                "service-reload",
                label("Reload", "重载"),
                true,
                Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyR)),
            );
            let close = MenuItem::with_id(
                "close-window",
                label("Close Window", "关闭窗口"),
                true,
                Some(Accelerator::new(None, Code::Escape)),
            );
            let quit = MenuItem::with_id(
                "quit",
                label("Quit Young Router", "退出漾路由"),
                true,
                Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyQ)),
            );
            let separator = PredefinedMenuItem::separator();
            let edit_separator = PredefinedMenuItem::separator();
            let edit_items = [
                PredefinedMenuItem::undo(Some(label("Undo", "撤销"))),
                PredefinedMenuItem::redo(Some(label("Redo", "重做"))),
                PredefinedMenuItem::cut(Some(label("Cut", "剪切"))),
                PredefinedMenuItem::copy(Some(label("Copy", "拷贝"))),
                PredefinedMenuItem::paste(Some(label("Paste", "粘贴"))),
                PredefinedMenuItem::select_all(Some(label("Select All", "全选"))),
            ];
            let app_menu = Submenu::with_items(
                label("Young Router", "漾路由"),
                true,
                &[
                    &about,
                    &preferences,
                    &separator,
                    &data,
                    &reload,
                    &close,
                    &quit,
                ],
            )
            .map_err(|error| error.to_string())?;
            let edit_menu = Submenu::with_items(
                label("Edit", "编辑"),
                true,
                &[
                    &edit_items[0],
                    &edit_items[1],
                    &edit_separator,
                    &edit_items[2],
                    &edit_items[3],
                    &edit_items[4],
                    &edit_items[5],
                ],
            )
            .map_err(|error| error.to_string())?;

            let file_new = MenuItem::with_id("native-file-new", label("New", "新建"), false, None);
            let file_open =
                MenuItem::with_id("native-file-open", label("Open…", "打开…"), false, None);
            let recent_clear = MenuItem::with_id(
                "native-file-recent-clear",
                label("Clear Menu", "清除菜单"),
                false,
                None,
            );
            let recent_menu =
                Submenu::with_items(label("Open Recent", "最近打开"), true, &[&recent_clear])
                    .map_err(|error| error.to_string())?;
            let file_close = PredefinedMenuItem::close_window(Some(label("Close", "关闭")));
            let file_save =
                MenuItem::with_id("native-file-save", label("Save…", "存储…"), false, None);
            let file_save_as = MenuItem::with_id(
                "native-file-save-as",
                label("Save As…", "存储为…"),
                false,
                None,
            );
            let file_page_setup = MenuItem::with_id(
                "native-file-page-setup",
                label("Page Setup…", "页面设置…"),
                false,
                None,
            );
            let file_print =
                MenuItem::with_id("native-file-print", label("Print…", "打印…"), false, None);
            let file_sep_one = PredefinedMenuItem::separator();
            let file_sep_two = PredefinedMenuItem::separator();
            let file_menu = Submenu::with_items(
                "File",
                true,
                &[
                    &file_new,
                    &file_open,
                    &recent_menu,
                    &file_sep_one,
                    &file_close,
                    &file_sep_two,
                    &file_save,
                    &file_save_as,
                    &file_page_setup,
                    &file_print,
                ],
            )
            .map_err(|error| error.to_string())?;

            let format_font = MenuItem::with_id("native-format-font", "Font", false, None);
            let format_align = MenuItem::with_id("native-format-align", "Text", false, None);
            let format_menu = Submenu::with_items("Format", true, &[&format_font, &format_align])
                .map_err(|error| error.to_string())?;

            let view_toolbar =
                MenuItem::with_id("native-view-toolbar", "Show Toolbar", false, None);
            let view_customize = MenuItem::with_id(
                "native-view-customize-toolbar",
                "Customize Toolbar…",
                false,
                None,
            );
            let view_sidebar =
                MenuItem::with_id("native-view-sidebar", "Show Sidebar", false, None);
            let view_separator = PredefinedMenuItem::separator();
            let view_fullscreen = PredefinedMenuItem::fullscreen(Some("Enter Full Screen"));
            let view_menu = Submenu::with_items(
                "View",
                true,
                &[
                    &view_toolbar,
                    &view_customize,
                    &view_sidebar,
                    &view_separator,
                    &view_fullscreen,
                ],
            )
            .map_err(|error| error.to_string())?;

            let window_minimize = PredefinedMenuItem::minimize(Some("Minimize"));
            let window_zoom = PredefinedMenuItem::maximize(Some("Zoom"));
            let window_separator = PredefinedMenuItem::separator();
            let window_close = PredefinedMenuItem::close_window(Some("Close Window"));
            let window_bring_front =
                PredefinedMenuItem::bring_all_to_front(Some("Bring All to Front"));
            let window_menu = Submenu::with_items(
                "Window",
                true,
                &[
                    &window_minimize,
                    &window_zoom,
                    &window_separator,
                    &window_close,
                    &window_bring_front,
                ],
            )
            .map_err(|error| error.to_string())?;

            let help_menu = Submenu::new("Help", true);
            let menu = Menu::new();
            menu.append(&app_menu).map_err(|error| error.to_string())?;
            menu.append(&file_menu).map_err(|error| error.to_string())?;
            menu.append(&edit_menu).map_err(|error| error.to_string())?;
            menu.append(&format_menu)
                .map_err(|error| error.to_string())?;
            menu.append(&view_menu).map_err(|error| error.to_string())?;
            menu.append(&window_menu)
                .map_err(|error| error.to_string())?;
            menu.append(&help_menu).map_err(|error| error.to_string())?;
            menu.init_for_nsapp();
            let tray = TrayIconBuilder::new()
                .with_tooltip("漾路由")
                .with_icon(icon)
                .with_icon_as_template(true)
                .with_menu_on_left_click(false)
                .build()
                .map_err(|error| error.to_string())?;
            return Ok(Self {
                icon: tray,
                icon_events,
                menu_events,
                actions: vec![
                    ("open-codex-settings".into(), preferences),
                    ("open-data-management".into(), data),
                    ("service-reload".into(), reload),
                    ("close-window".into(), close),
                    ("quit".into(), quit),
                ],
                app_menu,
                edit_menu,
                edit_items,
                standard_menus: [file_menu, format_menu, view_menu, window_menu],
                standard_items: vec![
                    ("native-file-new".into(), file_new),
                    ("native-file-open".into(), file_open),
                    ("native-file-recent-clear".into(), recent_clear),
                    ("native-file-save".into(), file_save),
                    ("native-file-save-as".into(), file_save_as),
                    ("native-file-page-setup".into(), file_page_setup),
                    ("native-file-print".into(), file_print),
                    ("native-format-font".into(), format_font),
                    ("native-format-align".into(), format_align),
                    ("native-view-toolbar".into(), view_toolbar),
                    ("native-view-customize-toolbar".into(), view_customize),
                    ("native-view-sidebar".into(), view_sidebar),
                ],
                standard_predefined: vec![
                    ("native-file-close".into(), file_close),
                    ("native-view-fullscreen".into(), view_fullscreen),
                    ("native-window-minimize".into(), window_minimize),
                    ("native-window-zoom".into(), window_zoom),
                    ("native-window-close".into(), window_close),
                    ("native-window-bring-front".into(), window_bring_front),
                ],
                about,
                english,
                quitting: false,
            });
        }
        #[cfg(target_os = "windows")]
        {
            let menu = Menu::new();
            let mut actions = Vec::new();
            let mut append = |id: &str, title: &str, enabled: bool| -> Result<(), String> {
                let item = MenuItem::new(title, enabled, None);
                menu.append(&item).map_err(|error| error.to_string())?;
                actions.push((id.to_owned(), item));
                Ok(())
            };
            append("toggle-autostart", "登录时自动启动", true)?;
            append("open-general-settings", "常规", true)?;
            append("open-providers-models", "供应商与模型", true)?;
            append("open-runtime-settings", "运行时", true)?;
            append("open-codex-settings", "外部", true)?;
            append("webdav-status", "WebDAV：未知", false)?;
            append("open-data-management", "备份与同步", true)?;
            append("open-logs", "任务与日志", true)?;
            append("service-start", "启动服务", true)?;
            append("service-stop", "停止服务", true)?;
            append("service-restart", "重启服务", true)?;
            append("service-reload", "重载服务", true)?;
            append("service-health", "检查健康状态", true)?;
            append("show-version", "版本信息", true)?;
            append("quit", "退出漾路由", true)?;
            let quit = actions
                .iter()
                .find(|(id, _)| id == "quit")
                .map(|(_, item)| item.clone())
                .expect("quit tray item");
            let tray = TrayIconBuilder::new()
                .with_tooltip("漾路由")
                .with_icon(icon)
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .map_err(|error| error.to_string())?;
            Ok(Self {
                icon: tray,
                icon_events,
                menu_events,
                actions,
                quit,
                english,
                quitting: false,
            })
        }
    }

    fn emit(&self, ctx: &egui::Context, action: &str) {
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::new(ACTION_DATA_KEY), action.to_owned());
        });
    }

    fn show(&self, ctx: &egui::Context) {
        #[cfg(target_os = "macos")]
        crate::set_activation_policy(true);
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.icon_events.try_recv() {
            if event.id() != self.icon.id() {
                continue;
            }
            if let TrayIconEvent::Click {
                button,
                button_state: MouseButtonState::Up,
                ..
            } = event
                && (cfg!(target_os = "macos") || button == tray_icon::MouseButton::Left)
            {
                // Both hosts open Providers & Models on a default click.
                self.show(ctx);
                self.emit(ctx, "open-providers-models");
            }
        }
        #[cfg(target_os = "macos")]
        while let Ok(event) = self.menu_events.try_recv() {
            let Some((action, _)) = self.actions.iter().find(|(_, item)| event.id == *item.id())
            else {
                continue;
            };
            let action = action.clone();
            if action == "quit" {
                self.quit(ctx);
            } else {
                self.show(ctx);
                self.emit(ctx, &action);
            }
        }
        #[cfg(target_os = "windows")]
        while let Ok(event) = self.menu_events.try_recv() {
            if event.id == *self.quit.id() {
                self.quit(ctx);
                continue;
            }
            let action = self
                .actions
                .iter()
                .find(|(_, item)| event.id == *item.id())
                .map(|(action, _)| action.clone());
            if let Some(action) = action {
                if action.starts_with("open-") || action == "show-version" {
                    self.show(ctx);
                }
                self.emit(ctx, &action);
            }
        }
        if ctx.input(|input| input.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            #[cfg(target_os = "macos")]
            crate::set_activation_policy(false);
        }
    }

    pub fn set_language(&mut self, english: bool) {
        if self.english == english {
            return;
        }
        self.english = english;
        #[cfg(target_os = "macos")]
        {
            let label = |en, zh| if english { en } else { zh };
            self.app_menu.set_text(label("Young Router", "漾路由"));
            self.edit_menu.set_text(label("Edit", "编辑"));
            for (menu, title) in self
                .standard_menus
                .iter()
                .zip(["File", "Format", "View", "Window"])
            {
                menu.set_text(title);
            }
            self.about
                .set_text(label("About Young Router", "关于漾路由"));
            for (item, title) in self.edit_items.iter().zip([
                label("Undo", "撤销"),
                label("Redo", "重做"),
                label("Cut", "剪切"),
                label("Copy", "拷贝"),
                label("Paste", "粘贴"),
                label("Select All", "全选"),
            ]) {
                item.set_text(title);
            }
            for (action, item) in &self.actions {
                let title = match action.as_str() {
                    "open-codex-settings" => label("Settings…", "设置…"),
                    "open-data-management" => label("Data Management", "数据管理"),
                    "service-reload" => label("Reload", "重载"),
                    "close-window" => label("Close Window", "关闭窗口"),
                    "quit" => label("Quit Young Router", "退出漾路由"),
                    _ => continue,
                };
                item.set_text(title);
            }
            for (action, item) in &self.standard_items {
                let title = match action.as_str() {
                    "native-file-new" => label("New", "新建"),
                    "native-file-open" => label("Open…", "打开…"),
                    "native-file-recent-clear" => label("Clear Menu", "清除菜单"),
                    "native-file-close-all" => label("Close All", "全部关闭"),
                    "native-file-save" => label("Save…", "存储…"),
                    "native-file-save-as" => label("Save As…", "存储为…"),
                    "native-file-page-setup" => label("Page Setup…", "页面设置…"),
                    "native-file-print" => label("Print…", "打印…"),
                    "native-format-font" => label("Font", "字体"),
                    "native-format-align" => label("Text", "文本"),
                    "native-view-toolbar" => label("Show Toolbar", "显示工具栏"),
                    "native-view-customize-toolbar" => label("Customize Toolbar…", "自定工具栏…"),
                    "native-view-sidebar" => label("Show Sidebar", "显示边栏"),
                    _ => continue,
                };
                item.set_text(title);
            }
            for (action, item) in &self.standard_predefined {
                let title = match action.as_str() {
                    "native-file-close" => label("Close", "关闭"),
                    "native-view-fullscreen" => label("Enter Full Screen", "进入全屏幕"),
                    "native-window-minimize" => label("Minimize", "最小化"),
                    "native-window-zoom" => label("Zoom", "缩放"),
                    "native-window-close" => label("Close Window", "关闭窗口"),
                    "native-window-bring-front" => label("Bring All to Front", "全部移到最前面"),
                    _ => continue,
                };
                item.set_text(title);
            }
        }
    }
}
