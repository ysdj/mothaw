//! Typography and editing behavior shared by forms in every viewport.

use eframe::egui::{self, Response, TextBuffer, TextEdit, Ui};
use egui::text::{CCursor, CCursorRange};
use shadcn_egui::style::{Prop, TextSize};

pub(crate) const INPUT_HEIGHT: f32 = 26.;
const INPUT_PADDING: f32 = 8.;

pub(crate) fn install_theme(theme: &mut shadcn_egui::Theme) {
    let style = std::sync::Arc::make_mut(&mut theme.style);
    // Replace the responsive size rules too: child windows must not switch
    // back to the 16pt browser input size below the MD breakpoint.
    style.input.text_size = Prop::fixed(TextSize::Px(crate::UI_FONT_SIZE));
    style.input.height = Prop::fixed(INPUT_HEIGHT);
    style.input.pad_left = Prop::fixed(INPUT_PADDING);
    style.input.pad_right = Prop::fixed(INPUT_PADDING);
    style.input.pad_top = Prop::fixed(2.);
    style.input.pad_bottom = Prop::fixed(2.);
    style.textarea.text_size = Prop::fixed(TextSize::Px(crate::UI_FONT_SIZE));
    style.button_size_sm.height = Prop::fixed(INPUT_HEIGHT);
    style.button_size_icon_sm.height = Prop::fixed(INPUT_HEIGHT);
    style.button_size_icon_sm.width = Prop::fixed(INPUT_HEIGHT);
    // The preset's pressed state translates the whole button down one pixel.
    // In an immediate-mode view that reads as a click-time wobble; keep the
    // pressed feedback in its colour and leave the geometry still.
    style.button.shift_y = Prop::default();
}

pub(crate) fn set_language(ctx: &egui::Context, english: bool) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::new("form-language"), english));
}

pub(crate) fn english(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(egui::Id::new("form-language")))
        .unwrap_or(false)
}

#[derive(Clone, Copy)]
enum EditAction {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

fn history_step(
    undoer: &mut egui::util::undoer::Undoer<(CCursorRange, String)>,
    mut current: (CCursorRange, String),
    redo: bool,
) -> Option<(CCursorRange, String)> {
    let text = current.1.clone();
    loop {
        let restored = if redo {
            undoer.redo(&current)
        } else {
            undoer.undo(&current)
        }?
        .clone();
        if restored.1 != text {
            return Some(restored);
        }
        // The editor also records selection changes. A menu undo/redo should
        // traverse these without requiring an extra click for the text edit.
        current = restored;
    }
}

fn apply_action(
    ctx: &egui::Context,
    id: egui::Id,
    value: &mut dyn TextBuffer,
    action: EditAction,
    secret: bool,
) -> bool {
    let mut state = TextEdit::load_state(ctx, id).unwrap_or_default();
    let range = state.cursor.char_range().unwrap_or_default();
    let current = (range, value.as_str().to_owned());
    let mut undoer = state.undoer();
    let mut changed = false;
    match action {
        EditAction::Undo | EditAction::Redo => {
            let restored = history_step(&mut undoer, current, matches!(action, EditAction::Redo));
            if let Some((cursor, text)) = restored {
                changed = true;
                value.replace_with(&text);
                state.cursor.set_char_range(Some(cursor));
            }
        }
        EditAction::Cut | EditAction::Copy => {
            if !range.is_empty() {
                if !secret {
                    ctx.copy_text(range.slice_str(value.as_str()).to_owned());
                }
                if matches!(action, EditAction::Cut) {
                    undoer.add_undo(&current);
                    let cursor = value.delete_selected(&range);
                    state.cursor.set_char_range(Some(CCursorRange::one(cursor)));
                    changed = true;
                }
            }
        }
        EditAction::Paste => request_paste(ctx, id),
        EditAction::SelectAll => state.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(0),
            CCursor::new(value.as_str().chars().count()),
        ))),
    }
    state.set_undoer(undoer);
    state.store(ctx, id);
    ctx.memory_mut(|memory| memory.request_focus(id));
    ctx.request_repaint();
    changed
}

#[cfg(not(target_arch = "wasm32"))]
fn request_paste(ctx: &egui::Context, id: egui::Id) {
    // Immediate native viewports do not process eframe's RequestPaste action.
    let result = arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .map_err(|error| error.to_string());
    ctx.data_mut(|data| data.insert_temp(id.with("paste-result"), Some(result)));
    ctx.request_repaint();
}

#[cfg(target_arch = "wasm32")]
fn request_paste(ctx: &egui::Context, id: egui::Id) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let promise = window.navigator().clipboard().read_text();
    let ctx = ctx.clone();
    wasm_bindgen_futures::spawn_local(async move {
        let result = wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .map(|value| value.as_string().unwrap_or_default())
            .map_err(|error| format!("{error:?}"));
        ctx.data_mut(|data| data.insert_temp(id.with("paste-result"), Some(result)));
        ctx.request_repaint();
    });
}

pub(crate) fn edit_menu(
    ui: &mut Ui,
    response: &mut Response,
    value: &mut dyn TextBuffer,
    secret: bool,
    multiline: bool,
) {
    if !response.enabled() {
        return;
    }
    let id = response.id;
    let editable = value.is_mutable();
    if editable
        && let Some(result) = ui
            .ctx()
            .data_mut(|data| {
                data.remove_temp::<Option<Result<String, String>>>(id.with("paste-result"))
            })
            .flatten()
    {
        match result {
            Ok(text) => {
                let text = if multiline {
                    text
                } else {
                    text.replace(['\r', '\n'], " ")
                };
                if !text.is_empty() {
                    let mut state = TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
                    let range = state.cursor.char_range().unwrap_or_default();
                    let mut undoer = state.undoer();
                    undoer.add_undo(&(range, value.as_str().to_owned()));
                    let mut cursor = value.delete_selected(&range);
                    value.insert_text_at(&mut cursor, &text, usize::MAX);
                    state.cursor.set_char_range(Some(CCursorRange::one(cursor)));
                    state.set_undoer(undoer);
                    state.store(ui.ctx(), id);
                    response.mark_changed();
                    ui.ctx().request_repaint();
                }
            }
            Err(_) => {
                let english = english(ui.ctx());
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    if english {
                        "Clipboard access failed. Use the paste keyboard shortcut."
                    } else {
                        "无法访问剪贴板，请使用粘贴快捷键。"
                    },
                );
            }
        }
    }

    // egui moves the caret on any pointer press, including a right-click.
    // Preserve an existing selection while opening and using its edit menu.
    let selection_id = id.with("context-selection");
    let mut state = TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
    if !editable {
        // TextEdit records cursor moves too; don't cache borrowed values in undo history.
        state.clear_undoer();
    }
    // TextEdit updates its horizontal offset from the caret on the next pass.
    // A stationary pointer beyond the edge no longer generates motion events.
    if !multiline
        && response.has_focus()
        && response.dragged_by(egui::PointerButton::Primary)
        && let Some(pos) = response.interact_pointer_pos()
        && let Some(range) = state.cursor.char_range()
        && ((pos.x <= response.rect.left() + INPUT_PADDING && range.primary.index > 0)
            || (pos.x >= response.rect.right() - INPUT_PADDING
                && range.primary.index < value.as_str().chars().count()))
    {
        ui.ctx().request_repaint();
    }
    let opening = response.hovered() && ui.input(|input| input.pointer.secondary_down());
    if opening {
        if let Some(range) = ui
            .ctx()
            .data(|data| data.get_temp::<CCursorRange>(selection_id))
            && !range.is_empty()
        {
            state.cursor.set_char_range(Some(range));
            state.clone().store(ui.ctx(), id);
        }
    } else if !response.context_menu_opened() {
        ui.ctx().data_mut(|data| {
            data.insert_temp(selection_id, state.cursor.char_range().unwrap_or_default());
        });
    }
    let range = state.cursor.char_range().unwrap_or_default();
    let english = english(ui.ctx());
    let labels = if english {
        ["Undo", "Redo", "Cut", "Copy", "Paste", "Select all"]
    } else {
        ["撤销", "重做", "剪切", "复制", "粘贴", "全选"]
    };
    let actions = [
        EditAction::Undo,
        EditAction::Redo,
        EditAction::Cut,
        EditAction::Copy,
        EditAction::Paste,
        EditAction::SelectAll,
    ];
    let mut selected = None;
    let menu_was_open = response.context_menu_opened();
    response.context_menu(|menu| {
        let current = (range, value.as_str().to_owned());
        let undoer = state.undoer();
        let enabled = [
            history_step(&mut undoer.clone(), current.clone(), false).is_some(),
            history_step(&mut undoer.clone(), current, true).is_some(),
            !range.is_empty(),
            !range.is_empty() && !secret,
            true,
            !value.as_str().is_empty(),
        ];
        menu.set_min_width(132.);
        for index in 0..labels.len() {
            if !editable && !matches!(actions[index], EditAction::Copy | EditAction::SelectAll) {
                continue;
            }
            if editable && matches!(index, 2 | 5) {
                menu.separator();
            }
            if menu
                .add_enabled(enabled[index], egui::Button::new(labels[index]))
                .clicked()
            {
                selected = Some(actions[index]);
                menu.close();
            }
        }
    });
    if menu_was_open {
        // The popup may close during this frame. Its keys must not reach a
        // parent form's close/submit handler after the menu has disappeared.
        ui.input_mut(|input| {
            input.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
            input.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
        });
    }
    if let Some(action) = selected {
        if apply_action(ui.ctx(), id, value, action, secret) {
            response.mark_changed();
        }
        let range = TextEdit::load_state(ui.ctx(), id)
            .and_then(|state| state.cursor.char_range())
            .unwrap_or_default();
        ui.ctx()
            .data_mut(|data| data.insert_temp(selection_id, range));
    }
}

pub(crate) fn field(ui: &mut Ui, label: &str, required: bool, contents: impl FnOnce(&mut Ui)) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = crate::kit::ROW_GAP;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.;
            ui.add(
                egui::Label::new(crate::SemiboldText::semibold(
                    egui::RichText::new(label).size(crate::UI_FONT_SIZE),
                ))
                .truncate(),
            );
            if required {
                ui.label(egui::RichText::new("*").color(ui.visuals().error_fg_color));
            }
        });
        contents(ui);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, FullOutput, PointerButton, Pos2, RawInput, Rect, Vec2};

    struct FormTest {
        ctx: egui::Context,
        value: String,
        id: egui::Id,
        rect: Rect,
        secret: bool,
        enabled: bool,
        changed: bool,
        time: f64,
        multiline: bool,
    }

    impl FormTest {
        fn new(value: &str) -> Self {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            set_language(&ctx, true);
            Self {
                ctx,
                value: value.into(),
                id: egui::Id::NULL,
                rect: Rect::NOTHING,
                secret: false,
                enabled: true,
                changed: false,
                time: 0.,
                multiline: false,
            }
        }

        fn frame(&mut self, events: Vec<Event>, width: f32) -> FullOutput {
            self.time += 0.1;
            self.ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 400.))),
                    events,
                    time: Some(self.time),
                    ..Default::default()
                },
                |ui| {
                    let response = if self.multiline {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.value)
                                .id(egui::Id::new("form-test-multiline"))
                                .desired_width(width - 32.),
                        )
                    } else {
                        crate::kit::text_field(
                            ui,
                            "field",
                            &mut self.value,
                            width - 32.,
                            self.enabled,
                            "Placeholder",
                            false,
                            self.secret,
                        )
                    };
                    self.id = response.id;
                    self.rect = response.rect;
                    self.changed = response.changed();
                    let _ = ui.button("Other focus target");
                },
            )
        }

        fn select(&self, start: usize, end: usize) {
            let mut state = TextEdit::load_state(&self.ctx, self.id).unwrap();
            state.cursor.set_char_range(Some(CCursorRange::two(
                CCursor::new(start),
                CCursor::new(end),
            )));
            state.store(&self.ctx, self.id);
            self.ctx.memory_mut(|memory| memory.request_focus(self.id));
        }

        fn menu(&mut self) -> FullOutput {
            // A real secondary click has its press and release in different frames.
            self.frame(vec![], 640.);
            let pos = self.rect.center();
            self.frame(pointer(pos, PointerButton::Secondary, true), 640.);
            self.frame(pointer(pos, PointerButton::Secondary, false), 640.);
            self.frame(vec![], 640.)
        }

        fn choose(&mut self, output: &FullOutput, label: &str) -> FullOutput {
            let pos = text_rect(output, label).expect(label).center();
            self.frame(pointer(pos, PointerButton::Primary, true), 640.);
            self.frame(pointer(pos, PointerButton::Primary, false), 640.)
        }

        fn click(&mut self, pos: Pos2) {
            self.frame(pointer(pos, PointerButton::Primary, true), 640.);
            self.frame(pointer(pos, PointerButton::Primary, false), 640.);
        }

        fn fast_click(&mut self, pos: Pos2) {
            for pressed in [true, false] {
                self.fast_button(pos, pressed);
            }
        }

        /// Keep consecutive clicks inside egui's click delay while advancing frames.
        fn fast_button(&mut self, pos: Pos2, pressed: bool) {
            self.time += 0.05;
            self.ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640., 400.))),
                    events: pointer(pos, PointerButton::Primary, pressed),
                    time: Some(self.time),
                    ..Default::default()
                },
                |ui| {
                    let response = if self.multiline {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.value)
                                .id(egui::Id::new("form-test-multiline")),
                        )
                    } else {
                        crate::kit::text_field(
                            ui,
                            "field",
                            &mut self.value,
                            608.,
                            self.enabled,
                            "Placeholder",
                            false,
                            self.secret,
                        )
                    };
                    self.id = response.id;
                    self.rect = response.rect;
                },
            );
        }

        fn selected_chars(&self) -> std::ops::Range<usize> {
            TextEdit::load_state(&self.ctx, self.id)
                .unwrap()
                .cursor
                .char_range()
                .unwrap()
                .as_sorted_char_range()
        }
    }

    fn pointer(pos: Pos2, button: PointerButton, pressed: bool) -> Vec<Event> {
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn text_rect(output: &FullOutput, label: &str) -> Option<Rect> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                Some(Rect::from_min_size(text.pos, text.galley.size()))
            }
            _ => None,
        })
    }

    fn text_position(output: &FullOutput, label: &str, cursor: usize) -> Pos2 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => Some(
                    // Put the pointer in the middle of a glyph, since a point
                    // on a zero-width caret rectangle is ambiguous for hit testing.
                    text.pos
                        + text
                            .galley
                            .pos_from_cursor(CCursor::new(cursor))
                            .center()
                            .to_vec2()
                        + egui::vec2(-2.0, 0.0),
                ),
                _ => None,
            })
            .expect("the input paints its text before it is clicked")
    }

    #[test]
    fn double_click_selects_a_word_on_press_and_keeps_it_through_release() {
        let mut form = FormTest::new("alpha beta gamma delta");
        let output = form.frame(vec![], 640.);
        let pos = text_position(&output, &form.value, 8);
        form.click(pos);
        assert_eq!(form.selected_chars(), 8..8);

        form.fast_button(pos, true);
        assert_eq!(form.selected_chars(), 6..10);
        // The pointer often stays down across repaint frames. Do not collapse
        // the word to a caret while waiting for release.
        form.fast_button(pos, true);
        assert_eq!(form.selected_chars(), 6..10);
        form.fast_button(pos, false);
        assert_eq!(form.selected_chars(), 6..10);
    }

    #[test]
    fn triple_click_selects_a_line_on_press_in_singleline_and_multiline_inputs() {
        for (multiline, value, cursor, word, line) in [
            (false, "alpha beta gamma", 8, 6..10, 0..16),
            (true, "alpha beta\ngamma delta", 14, 11..16, 11..22),
        ] {
            let mut form = FormTest::new(value);
            form.multiline = multiline;
            let output = form.frame(vec![], 640.);
            let pos = text_position(&output, &form.value, cursor);
            form.frame(vec![], 640.);
            form.fast_click(pos);
            form.fast_button(pos, true);
            assert_eq!(form.selected_chars(), word, "double-click press");
            form.fast_button(pos, false);
            assert_eq!(form.selected_chars(), word, "double-click release");

            form.fast_click(pos);
            form.fast_click(pos);
            form.fast_button(pos, true);
            assert_eq!(form.selected_chars(), line, "triple-click press");
            form.fast_button(pos, false);
            assert_eq!(form.selected_chars(), line, "triple-click release");
        }
    }

    #[test]
    fn shared_inputs_keep_thirteen_point_text_and_compact_height_at_both_breakpoints() {
        for width in [420., 1080.] {
            for value in ["https://example.test/v1", "供应商名称", ""] {
                let mut form = FormTest::new(value);
                let output = form.frame(vec![], width);
                assert!(
                    (form.rect.height() - INPUT_HEIGHT).abs() < 0.1,
                    "{:?}",
                    form.rect
                );
                let label = if value.is_empty() {
                    "Placeholder"
                } else {
                    value
                };
                let (index, text) = output
                    .shapes
                    .iter()
                    .enumerate()
                    .find_map(|(index, shape)| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => {
                            Some((index, text))
                        }
                        _ => None,
                    })
                    .expect("the input paints its text");
                for section in &text.galley.job.sections {
                    assert_eq!(section.format.font_id.size, crate::UI_FONT_SIZE);
                }
                assert!(form.rect.contains(text.pos), "text is inside its field");
                assert!(
                    !output.shapes[index + 1..].iter().any(|shape| {
                        matches!(&shape.shape, egui::Shape::Rect(rect)
                        if rect.rect.contains_rect(form.rect) && rect.fill.a() == 255)
                    }),
                    "an opaque field background must not cover the text"
                );
            }
        }
    }

    #[test]
    fn right_click_preserves_unicode_selection_and_copy_returns_focus() {
        let mut form = FormTest::new("a中文😀z");
        form.frame(vec![], 640.);
        form.select(1, 4);
        let menu = form.menu();
        for label in ["Undo", "Redo", "Cut", "Copy", "Paste", "Select all"] {
            assert!(text_rect(&menu, label).is_some(), "{label}");
        }
        let range = TextEdit::load_state(&form.ctx, form.id)
            .unwrap()
            .cursor
            .char_range()
            .unwrap();
        assert_eq!(range.as_sorted_char_range(), 1..4);
        let copied = form.choose(&menu, "Copy");
        assert!(
            copied
                .platform_output
                .commands
                .contains(&egui::OutputCommand::CopyText("中文😀".into()))
        );
        assert_eq!(form.value, "a中文😀z");
        assert!(form.ctx.memory(|memory| memory.has_focus(form.id)));
    }

    #[test]
    fn menu_cut_undo_redo_and_paste_use_the_same_editor() {
        let mut form = FormTest::new("a中文😀z");
        form.frame(vec![], 640.);
        form.select(1, 4);
        let menu = form.menu();
        let cut = form.choose(&menu, "Cut");
        assert_eq!(form.value, "az");
        assert!(form.changed);
        assert!(
            cut.platform_output
                .commands
                .contains(&egui::OutputCommand::CopyText("中文😀".into()))
        );
        let menu = form.menu();
        form.choose(&menu, "Undo");
        assert_eq!(form.value, "a中文😀z");
        let menu = form.menu();
        form.choose(&menu, "Redo");
        assert_eq!(form.value, "az");
        let menu = form.menu();
        form.choose(&menu, "Select all");
        form.ctx.data_mut(|data| {
            data.insert_temp(
                form.id.with("paste-result"),
                Some(Ok::<_, String>("new\nvalue".to_owned())),
            );
        });
        form.frame(vec![], 640.);
        assert_eq!(form.value, "new value");
        assert!(form.changed);
        assert!(form.ctx.memory(|memory| memory.has_focus(form.id)));
        let menu = form.menu();
        form.choose(&menu, "Undo");
        assert_eq!(form.value, "az");
    }

    #[test]
    fn menu_undo_and_redo_skip_cursor_only_history_entries() {
        let mut form = FormTest::new("before");
        form.frame(vec![], 640.);
        form.select(0, 6);
        form.frame(vec![], 640.);
        form.frame(vec![Event::Text("after".into())], 640.);
        let mut state = TextEdit::load_state(&form.ctx, form.id).unwrap();
        let mut undoer = state.undoer();
        undoer.add_undo(&(CCursorRange::one(CCursor::new(5)), "after".into()));
        state.set_undoer(undoer);
        state.store(&form.ctx, form.id);
        form.select(2, 2);
        let menu = form.menu();
        form.choose(&menu, "Undo");
        assert_eq!(form.value, "before");
        let menu = form.menu();
        form.choose(&menu, "Redo");
        assert_eq!(form.value, "after");
    }

    #[test]
    fn menu_dismissal_keys_do_not_reach_the_parent_form() {
        for key in [egui::Key::Escape, egui::Key::Enter] {
            let mut form = FormTest::new("draft");
            form.frame(vec![], 640.);
            form.menu();
            form.frame(
                vec![Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                640.,
            );
            assert!(!form.ctx.input(|input| input.key_pressed(key)));
            if key == egui::Key::Escape {
                assert!(!egui::Popup::is_any_open(&form.ctx));
            }
            assert_eq!(form.value, "draft");
        }
    }

    #[test]
    fn password_copy_is_disabled_and_disabled_fields_have_no_edit_menu() {
        let mut form = FormTest::new("private");
        form.secret = true;
        form.frame(vec![], 640.);
        form.select(0, 7);
        let menu = form.menu();
        let result = form.choose(&menu, "Copy");
        assert!(
            !result
                .platform_output
                .commands
                .iter()
                .any(|cmd| matches!(cmd, egui::OutputCommand::CopyText(_)))
        );
        assert_eq!(form.value, "private");
        form.frame(
            vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            640.,
        );
        form.enabled = false;
        let output = form.menu();
        assert!(text_rect(&output, "Paste").is_none());
    }
}
