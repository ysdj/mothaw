use super::*;

#[test]
fn media_menu_has_no_mode_selection_and_checkboxes_work_with_an_empty_pattern() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut page = Providers::default();
    page.model_search = filter::ModelFilter::new("re:");
    let mut trigger = egui::Pos2::ZERO;
    let frame = |events| egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            Vec2::new(500., 400.),
        )),
        events,
        ..Default::default()
    };
    let _ = ctx.run_ui(frame(vec![]), |ui| {
        trigger = ui
            .scope(|ui| page.media_filter_button(ui, 0, true))
            .response
            .rect
            .center();
    });
    let click = |pos| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };
    let _ = ctx.run_ui(frame(click(trigger)), |ui| {
        ui.scope(|ui| page.media_filter_button(ui, 0, true));
    });
    let output = ctx.run_ui(frame(vec![]), |ui| {
        ui.scope(|ui| page.media_filter_button(ui, 0, true));
    });
    let labels = output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some((
                text.galley.text().to_owned(),
                text.pos + text.galley.size() / 2.,
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    let hide_images = labels
        .iter()
        .find(|(label, _)| label == "Hide images")
        .expect("media menu must open")
        .1;
    assert!(labels.iter().any(|(label, _)| label == "Hide audio/video"));
    for mode in ["Keyword", "Regex", "Wildcard", "Expression"] {
        assert!(!labels.iter().any(|(label, _)| label == mode));
    }
    let _ = ctx.run_ui(frame(click(hide_images)), |ui| {
        ui.scope(|ui| page.media_filter_button(ui, 0, true));
    });
    assert_eq!(page.model_search.text, "re: -type:image");
    assert!(!page.model_search.media().include_images);
    assert!(page.model_search.error().is_none());
    assert_eq!(page.route_search.text, "-type:image");
}

fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    }
}

fn toolbar_frame(
    ctx: &egui::Context,
    page: &mut Providers,
    api: &Api,
    routes: bool,
    events: Vec<egui::Event>,
) {
    let _ = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(780., 200.),
            )),
            events,
            ..Default::default()
        },
        |ui| {
            page.provider_toolbar(ui, api, routes);
        },
    );
}

#[test]
fn typed_media_flags_and_clear_update_both_tabs() {
    let ctx = egui::Context::default();
    crate::install_style(&ctx);
    let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
    api.snapshot =
        json!({"language":"en","domains":{"providers_models":{"providers":[{}]}}}).into();
    let mut page = Providers::default();
    toolbar_frame(&ctx, &mut page, &api, false, vec![key(egui::Key::F)]);
    toolbar_frame(
        &ctx,
        &mut page,
        &api,
        false,
        vec![egui::Event::Paste("gpt -type:image".into())],
    );
    assert!(!page.model_search.media().include_images);
    assert_eq!(page.route_search.text, "-type:image");
    toolbar_frame(&ctx, &mut page, &api, true, vec![key(egui::Key::F)]);
    toolbar_frame(
        &ctx,
        &mut page,
        &api,
        true,
        vec![
            key(egui::Key::A),
            egui::Event::Paste("-aaaa -type:audio-video".into()),
        ],
    );
    assert!(page.model_search.media().include_images);
    assert!(!page.model_search.media().include_audio_video);
    assert_eq!(page.model_search.text, "gpt -type:audio-video");
    toolbar_frame(
        &ctx,
        &mut page,
        &api,
        true,
        vec![
            key(egui::Key::A),
            egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(page.route_search.is_empty());
    assert_eq!(page.model_search.text, "gpt");
    assert_eq!(page.model_search.media(), filter::MediaFilter::default());
}

#[test]
fn checkbox_state_round_trips_without_losing_boolean_or_code_queries() {
    let ctx = egui::Context::default();
    let mut page = Providers::default();
    page.model_search = filter::ModelFilter::new("((C OR D) AND B) -mini");
    page.route_search = filter::ModelFilter::new(r#"expr: name.contains("gpt")"#);
    page.sync_media_filters(
        &ctx,
        filter::MediaFilter {
            include_images: false,
            include_audio_video: false,
        },
    );
    assert_eq!(
        page.model_search.text,
        "((C OR D) AND B) -mini -type:image -type:audio-video"
    );
    assert_eq!(
        page.route_search.text,
        r#"expr: name.contains("gpt") -type:image -type:audio-video"#
    );
    let serialized_memory = ctx.memory(serde_json::to_string).unwrap();
    let restored_ctx = egui::Context::default();
    let restored_memory = serde_json::from_str(&serialized_memory).unwrap();
    restored_ctx.memory_mut(|memory| *memory = restored_memory);
    let mut restored = Providers::default();
    restored.restore_media_filters(&restored_ctx);
    assert_eq!(restored.model_search.media(), page.model_search.media());
    assert_eq!(restored.route_search.media(), page.route_search.media());
    page.sync_media_filters(&ctx, filter::MediaFilter::default());
    assert_eq!(page.model_search.text, "((C OR D) AND B) -mini");
    assert_eq!(page.route_search.text, r#"expr: name.contains("gpt")"#);
}

#[test]
fn model_index_preserves_regex_case_and_reports_expression_errors() {
    let snapshot = std::sync::Arc::new(
        json!({"providers":[{"id":"local","display_name":"local","models":[
            {"id":"a","model_name":"GPT-6","upstream_model":"upstream"},
            {"id":"b","model_name":"gpt-6-mini","upstream_model":"upstream"},
            {"id":"c","model_name":"image","serves_images":true},
            {"id":"d","model_name":"audio","serves_audio":true},
            {"id":"e","model_name":"video","serves_video":true}
        ]}]}),
    );
    let provider = &snapshot["providers"][0];
    let mut index = table::ModelIndex::default();
    for (query, expected) in [
        ("gpt -mini", vec!["a"]),
        ("re:\"(?-i)^GPT\"", vec!["a"]),
        ("glob:gpt-*", vec!["a", "b"]),
        ("gpt-*", vec!["a", "b"]),
        ("^GPT-6$", vec!["a"]),
        ("re: -type:image -type:audio-video", vec!["a", "b"]),
        ("-type:image", vec!["a", "b", "d", "e"]),
        ("expr: 1", vec![]),
    ] {
        let filter = filter::ModelFilter::new(query);
        let list = index.get(&snapshot, provider, &filter, &[], filter.media());
        assert_eq!(list.ids, expected, "{query}");
        assert_eq!(list.error.is_some(), query == "expr: 1");
        if query == "-type:image" {
            assert_eq!(list.hidden_media.images, 1);
            assert_eq!(list.hidden_media.audio, 0);
            assert_eq!(list.hidden_media.video, 0);
        }
        if query == "re: -type:image -type:audio-video" {
            assert_eq!(list.hidden_media.images, 1);
            assert_eq!(list.hidden_media.audio, 1);
            assert_eq!(list.hidden_media.video, 1);
        }
        assert!(std::sync::Arc::ptr_eq(
            &list,
            &index.get(&snapshot, provider, &filter, &[], filter.media())
        ));
    }
}
