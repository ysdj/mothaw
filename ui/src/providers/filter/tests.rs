use super::*;
use serde_json::json;

fn matches(query: &str, name: &str) -> bool {
    ModelFilter::new(query)
        .matches(&Value::Null, &json!({"model_name":name}))
        .unwrap()
}

#[test]
fn exclusions_and_boolean_precedence() {
    for (query, name, expected) in [
        ("-aaaa", "gpt-aaaa", false),
        ("-aaaa", "gpt-bbbb", true),
        ("gpt -mini -preview", "GPT-6", true),
        ("gpt -mini -preview", "gpt-6-mini", false),
        ("gpt NOT mini", "gpt-mini", false),
        ("gpt AND NOT mini", "gpt-max", true),
        ("((C OR D) AND B)", "C B", true),
        ("((C OR D) AND B)", "D B", true),
        ("((C OR D) AND B)", "C", false),
        ("((C OR D) AND B)", "B", false),
        ("alpha OR beta AND gamma", "alpha", true),
        ("alpha OR beta AND gamma", "beta", false),
        ("alpha OR beta AND gamma", "beta gamma", true),
        ("(alpha OR beta) AND gamma", "alpha", false),
        ("-(alpha OR beta)", "gamma", true),
        ("-(alpha OR beta)", "alpha", false),
        ("NOT NOT alpha", "alpha", true),
        ("alpha and beta", "alpha beta", true),
        ("alpha or beta", "beta", true),
        ("\"a  b\"", "a  b", true),
        ("\"a  b\"", "a b", false),
        ("-\"mini preview\"", "gpt-mini preview", false),
        ("gpt-6.3", "gpt-6x3", false),
        ("name.com", "name.com", true),
        ("name.com", "nameXcom", false),
        ("\"model(1m)\"", "model(1m)", true),
        ("\"OR\"", "router", false),
        ("text:\"re:foo\"", "re:foo", true),
        ("", "anything", true),
    ] {
        assert_eq!(matches(query, name), expected, "{query} on {name}");
    }
}

#[test]
fn regex_and_glob_use_upstream_syntax() {
    for (query, name, expected) in [
        (r"re:^gpt-6\.3$", "gpt-6.3", true),
        ("re:^(gpt|claude)- AND -preview", "gpt-6", true),
        ("re:^(gpt|claude)- AND -preview", "claude-preview", false),
        ("re:\"(?-i)^GPT\"", "gpt-6", false),
        ("glob:*{image,video}*", "gpt-IMAGE-2", true),
        ("glob:gpt-?", "gpt-6", true),
        ("glob:gpt-[5-9]", "gpt-6", true),
        ("glob:gpt-*", "vendor/gpt-6", false),
        ("glob:vendor/*", "vendor/gpt-6", true),
        (r#"glob:"model\[test\]""#, "model[test]", true),
    ] {
        assert_eq!(matches(query, name), expected, "{query} on {name}");
    }
}

#[test]
fn invalid_queries_report_errors() {
    for query in [
        "re:[",
        "re:(foo",
        "glob:[",
        "foo AND",
        "(foo OR",
        "foo OR )",
        "-",
        "expr: unknown_name",
        "expr: let x = 1",
        "expr: loop {}",
        "expr: eval(\"1\")",
    ] {
        assert!(ModelFilter::new(query).error().is_some(), "{query}");
    }
}

#[test]
fn syntax_is_inferred_without_mode_selection() {
    for (query, name, expected) in [
        ("gpt-6.3", "gpt-6.3", true),
        ("gpt-6.3", "gpt-6x3", false),
        ("gpt-*", "GPT-6.3", true),
        ("gpt-* -mini", "gpt-6-mini", false),
        ("*{image,video}*", "gpt-image-2", true),
        ("gpt-[5-9]", "gpt-6", true),
        ("gpt-?", "gpt-6", true),
        ("gpt-[ab]", "gpt-a", true),
        ("^(gpt|claude)-", "claude-opus", true),
        ("^(gpt|claude)- AND -mini", "gpt-mini", false),
        ("(gpt|claude)-.*", "claude-opus", true),
        (r"^gpt-\d+", "gpt-6", true),
        ("gpt-[0-9]+", "gpt-63", true),
        ("(gpt-)+6", "gpt-gpt-6", true),
        ("((gpt-* OR claude-*) AND -mini)", "claude-opus", true),
        ("((gpt-* OR claude-*) AND -mini)", "gpt-mini", false),
        ("\"gpt-*\"", "gpt-6", false),
        ("\"gpt-*\"", "gpt-*", true),
    ] {
        assert_eq!(matches(query, name), expected, "{query} on {name}");
    }
    let model = json!({"model_name":"gpt-6","enabled":true,"order":0.5});
    for query in [
        r#"enabled && name.contains("gpt")"#,
        "order < 1.0",
        r#"name.starts_with("gpt")"#,
        r#"(enabled && name.contains("gpt"))"#,
        "!!enabled",
    ] {
        assert!(
            ModelFilter::new(query)
                .matches(&Value::Null, &model)
                .unwrap(),
            "{query}"
        );
    }
    assert!(
        !ModelFilter::new("!enabled")
            .matches(&Value::Null, &model)
            .unwrap()
    );
}

#[test]
fn empty_pattern_and_media_flags_do_not_hide_all_models() {
    let model = json!({"model_name":"gpt-6"});
    for prefix in ["", "re:", "regex:", "glob:", "expr:"] {
        let mut query = ModelFilter::new(&format!("{prefix} -type:image -type:audio-video"));
        assert!(query.error().is_none(), "{}", query.text);
        assert!(query.matches(&Value::Null, &model).unwrap());
        assert!(!query.media().include_images);
        assert!(!query.media().include_audio_video);
        query.set_media(MediaFilter::default());
        assert!(query.error().is_none());
    }
}

#[test]
fn code_evaluates_record_fields_and_requires_a_boolean() {
    let provider = json!({"display_name":"local"});
    let model = json!({"model_name":"gpt-6","enabled":true,"order":0.5});
    let query = ModelFilter::new(
        r#"expr: enabled && name.contains("gpt") && order < 1.0 && provider == "local" && kind == "text""#,
    );
    assert!(query.matches(&provider, &model).unwrap());
    assert!(
        !query
            .matches(
                &provider,
                &json!({"model_name":"gpt-6","enabled":false,"order":0.5})
            )
            .unwrap()
    );
    assert!(
        ModelFilter::new("expr: 123")
            .matches(&provider, &model)
            .is_err()
    );
}

#[test]
fn media_modifiers_round_trip_without_changing_body() {
    for body in [
        "gpt -mini",
        r#"expr: name.contains("-type:image")"#,
        r#"re:"^foo  bar$""#,
        "glob:*{image,video}*",
        "",
    ] {
        let mut query = ModelFilter::new(body);
        for media in [
            MediaFilter {
                include_images: false,
                include_audio_video: true,
            },
            MediaFilter {
                include_images: false,
                include_audio_video: false,
            },
            MediaFilter::default(),
        ] {
            query.set_media(media);
            assert_eq!(query_parts(&query.text), (body, media));
            assert_eq!(ModelFilter::new(&query.text).media(), media);
        }
    }
    let query = ModelFilter::new("-type:image gpt -type:audio-video -type:image");
    assert_eq!(query_parts(&query.text).0, "gpt");
    assert!(!query.media().include_images && !query.media().include_audio_video);
}

#[test]
fn media_classification_keeps_vision_chat_and_prioritizes_video_audio() {
    let filter = MediaFilter {
        include_images: false,
        include_audio_video: true,
    };
    assert!(filter.includes(&json!({"supports_vision":true})));
    assert!(!filter.includes(&json!({"serves_images":true})));
    assert!(filter.includes(&json!({"serves_video":true,"serves_images":true})));
    assert!(
        !MediaFilter {
            include_audio_video: false,
            ..filter
        }
        .includes(&json!({"model_info_extra":{"mode":"audio_transcription"}}))
    );
}
