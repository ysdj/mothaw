use eframe::egui;
use globset::{GlobBuilder, GlobMatcher};
use pest::{Parser, iterators::Pair};
use pest_derive::Parser;
use regex::{Regex, RegexBuilder};
use rhai::{Engine, Scope};
use serde_json::Value;

use super::text;

#[cfg(test)]
mod tests;

pub(super) fn help(en: bool) -> &'static str {
    if en {
        include_str!("filter/help.en.txt")
    } else {
        include_str!("filter/help.zh-Hans.txt")
    }
}

#[derive(Parser)]
#[grammar = "providers/filter.pest"]
struct QueryParser;

const HIDE_IMAGES: &str = "-type:image";
const HIDE_AUDIO_VIDEO: &str = "-type:audio-video";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MediaFilter {
    pub include_images: bool,
    pub include_audio_video: bool,
}

const INCLUDE_IMAGES_ID: &str = "provider-filter-include-images";
const INCLUDE_AUDIO_VIDEO_ID: &str = "provider-filter-include-audio-video";

impl Default for MediaFilter {
    fn default() -> Self {
        Self {
            include_images: true,
            include_audio_video: true,
        }
    }
}

impl MediaFilter {
    pub fn includes(self, model: &Value) -> bool {
        match model_kind(model) {
            "image" => self.include_images,
            "audio" | "video" => self.include_audio_video,
            _ => true,
        }
    }
}

pub(super) fn load_media_filter(ctx: &egui::Context) -> Option<MediaFilter> {
    ctx.data_mut(|data| {
        let include_images = data.get_persisted::<bool>(egui::Id::new(INCLUDE_IMAGES_ID));
        let include_audio_video = data.get_persisted::<bool>(egui::Id::new(INCLUDE_AUDIO_VIDEO_ID));
        (include_images.is_some() || include_audio_video.is_some()).then(|| MediaFilter {
            include_images: include_images.unwrap_or(true),
            include_audio_video: include_audio_video.unwrap_or(true),
        })
    })
}

pub(super) fn store_media_filter(ctx: &egui::Context, media: MediaFilter) {
    ctx.data_mut(|data| {
        data.insert_persisted(egui::Id::new(INCLUDE_IMAGES_ID), media.include_images);
        data.insert_persisted(
            egui::Id::new(INCLUDE_AUDIO_VIDEO_ID),
            media.include_audio_video,
        );
    });
}

#[derive(Default)]
pub(super) struct HiddenMediaCounts {
    pub images: usize,
    pub audio: usize,
    pub video: usize,
}

impl HiddenMediaCounts {
    pub fn add(&mut self, model: &Value) {
        match model_kind(model) {
            "image" => self.images += 1,
            "audio" => self.audio += 1,
            "video" => self.video += 1,
            _ => {}
        }
    }
}

pub(super) fn model_kind(model: &Value) -> &'static str {
    let mode = text(&model["model_info_extra"]["mode"]);
    if model["serves_video"] == true || mode == "video_generation" {
        "video"
    } else if model["serves_audio"] == true
        || matches!(
            mode,
            "audio_generation" | "audio_speech" | "audio_transcription" | "realtime"
        )
    {
        "audio"
    } else if model["serves_images"] == true || matches!(mode, "image_generation" | "image_edit") {
        "image"
    } else {
        "text"
    }
}

enum Term {
    Keyword(String),
    Regex(Regex),
    Glob(GlobMatcher),
}

enum Predicate {
    Term(Term),
    Not(Box<Self>),
    And(Vec<Self>),
    Or(Vec<Self>),
    Code(Box<(Engine, rhai::AST)>),
}

/// Query text owns its compiled predicate and derived media flags.
pub(super) struct ModelFilter {
    pub text: String,
    predicate: Result<Predicate, String>,
    media: MediaFilter,
}

impl Default for ModelFilter {
    fn default() -> Self {
        Self::new("")
    }
}

fn query_parts(query: &str) -> (&str, MediaFilter) {
    let mut body = query.trim();
    let mut media = MediaFilter::default();
    // Global modifiers at either end leave quoted strings and regexes intact.
    loop {
        let first = body.split_whitespace().next().unwrap_or_default();
        match first {
            HIDE_IMAGES => media.include_images = false,
            HIDE_AUDIO_VIDEO => media.include_audio_video = false,
            _ => break,
        }
        body = body[first.len()..].trim_start();
    }
    loop {
        let last = body.split_whitespace().next_back().unwrap_or_default();
        match last {
            HIDE_IMAGES => media.include_images = false,
            HIDE_AUDIO_VIDEO => media.include_audio_video = false,
            _ => break,
        }
        body = body[..body.len() - last.len()].trim_end();
    }
    (body, media)
}

fn unquote(pair: Pair<'_, Rule>) -> String {
    let raw = pair.as_str();
    if !matches!(pair.as_rule(), Rule::double_quoted | Rule::single_quoted) {
        return raw.to_owned();
    }
    let quote = raw.chars().next().unwrap();
    let mut chars = raw[1..raw.len() - 1].chars().peekable();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && chars
                .peek()
                .is_some_and(|next| *next == quote || *next == '\\')
        {
            result.push(chars.next().unwrap());
        } else {
            result.push(ch);
        }
    }
    result
}

fn compile_pair(pair: Pair<'_, Rule>) -> Result<Predicate, String> {
    Ok(match pair.as_rule() {
        Rule::disjunction => Predicate::Or(
            pair.into_inner()
                .filter(|pair| pair.as_rule() != Rule::or_op)
                .map(compile_pair)
                .collect::<Result<_, _>>()?,
        ),
        Rule::conjunction => Predicate::And(
            pair.into_inner()
                .filter(|pair| pair.as_rule() != Rule::and_op)
                .map(compile_pair)
                .collect::<Result<_, _>>()?,
        ),
        Rule::unary => {
            let mut children = pair.into_inner().collect::<Vec<_>>();
            let mut predicate = compile_pair(children.pop().unwrap())?;
            for _ in children {
                predicate = Predicate::Not(Box::new(predicate));
            }
            predicate
        }
        Rule::group => compile_pair(pair.into_inner().next().unwrap())?,
        Rule::phrase | Rule::literal => Predicate::Term(Term::Keyword(
            unquote(pair.into_inner().next().unwrap()).to_lowercase(),
        )),
        Rule::word => {
            let pattern = pair.as_str();
            if pattern.contains(['*', '?', '[']) || (pattern.contains('{') && pattern.contains(','))
            {
                Predicate::Term(Term::Glob(
                    GlobBuilder::new(pattern)
                        .case_insensitive(true)
                        .literal_separator(false)
                        .backslash_escape(true)
                        .build()
                        .map_err(|error| error.to_string())?
                        .compile_matcher(),
                ))
            } else {
                Predicate::Term(Term::Keyword(pattern.to_lowercase()))
            }
        }
        Rule::regex | Rule::auto_regex => {
            let pattern = if pair.as_rule() == Rule::auto_regex {
                pair.as_str().to_owned()
            } else {
                unquote(pair.into_inner().next().unwrap())
            };
            Predicate::Term(Term::Regex(
                RegexBuilder::new(&pattern)
                    .case_insensitive(true)
                    .build()
                    .map_err(|error| error.to_string())?,
            ))
        }
        Rule::glob => {
            let pattern = unquote(pair.into_inner().next().unwrap());
            Predicate::Term(Term::Glob(
                GlobBuilder::new(&pattern)
                    .case_insensitive(true)
                    .literal_separator(false)
                    .backslash_escape(true)
                    .build()
                    .map_err(|error| error.to_string())?
                    .compile_matcher(),
            ))
        }
        _ => unreachable!("unexpected query grammar rule"),
    })
}

fn code_scope(provider: &Value, model: &Value) -> Scope<'static> {
    let mut scope = Scope::new();
    for (name, value) in [
        ("name", text(&model["model_name"])),
        ("upstream", text(&model["upstream_model"])),
        ("provider", text(&provider["display_name"])),
        ("key", text(&model["api_key_name"])),
        ("account", text(&model["account_ref"])),
        ("kind", model_kind(model)),
    ] {
        scope.push(name, value.to_owned());
    }
    scope.push("enabled", model["enabled"] != false);
    scope.push("order", model["order"].as_f64().unwrap_or_default());
    scope
}

fn compile(body: &str) -> Result<Predicate, String> {
    if ["re:", "regex:", "glob:", "expr:"].contains(&body.trim()) {
        return Ok(Predicate::And(Vec::new()));
    }
    let expression = body.strip_prefix("expr:").or_else(|| {
        let first =
            body.trim_start_matches(|ch: char| ch == '(' || ch == '!' || ch.is_whitespace());
        [
            "name", "upstream", "provider", "key", "account", "kind", "enabled", "order",
        ]
        .iter()
        .find_map(|field| {
            let rest = first.strip_prefix(field)?.trim_start();
            (["==", "!=", "<=", ">=", "<", ">", "&&", "||"]
                .iter()
                .any(|operator| rest.starts_with(operator))
                || (rest.starts_with('.') && rest.contains('(')))
            .then_some(body)
            .or_else(|| (first != body && rest.trim_matches(')').is_empty()).then_some(body))
        })
    });
    if let Some(expression) = expression {
        let mut engine = Engine::new();
        engine
            .set_strict_variables(true)
            .set_max_operations(10_000)
            .set_max_expr_depths(32, 32)
            .set_max_string_size(16_384)
            .set_max_array_size(128)
            .set_max_map_size(32)
            .disable_symbol("eval")
            .disable_symbol("print")
            .disable_symbol("debug");
        let ast = engine
            .compile_expression_with_scope(
                &code_scope(&Value::Null, &Value::Null),
                expression.trim(),
            )
            .map_err(|error| error.to_string())?;
        return Ok(Predicate::Code(Box::new((engine, ast))));
    }
    let query = QueryParser::parse(Rule::query, body)
        .map_err(|error| error.to_string())?
        .next()
        .unwrap();
    match query.into_inner().next() {
        Some(pair) if pair.as_rule() != Rule::EOI => compile_pair(pair),
        _ => Ok(Predicate::And(Vec::new())),
    }
}

impl Predicate {
    fn matches(&self, records: &[(&Value, &Value)]) -> Result<bool, String> {
        match self {
            Self::Term(term) => Ok(records.iter().any(|(provider, model)| {
                [
                    text(&model["model_name"]),
                    text(&model["upstream_model"]),
                    text(&provider["display_name"]),
                    text(&model["api_key_name"]),
                    text(&model["account_ref"]),
                ]
                .iter()
                .any(|value| match term {
                    Term::Keyword(needle) => value.to_lowercase().contains(needle),
                    Term::Regex(regex) => regex.is_match(value),
                    Term::Glob(glob) => glob.is_match(value),
                })
            })),
            Self::Not(predicate) => Ok(!predicate.matches(records)?),
            Self::And(predicates) => {
                for predicate in predicates {
                    if !predicate.matches(records)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::Or(predicates) => {
                for predicate in predicates {
                    if predicate.matches(records)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::Code(program) => {
                for (provider, model) in records {
                    if program
                        .0
                        .eval_ast_with_scope::<bool>(&mut code_scope(provider, model), &program.1)
                        .map_err(|error| error.to_string())?
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

impl ModelFilter {
    pub fn new(query: &str) -> Self {
        let mut filter = Self {
            text: query.to_owned(),
            predicate: Ok(Predicate::And(Vec::new())),
            media: MediaFilter::default(),
        };
        filter.refresh();
        filter
    }

    pub fn refresh(&mut self) {
        let (body, media) = query_parts(&self.text);
        self.media = media;
        self.predicate = compile(body);
    }

    pub fn media(&self) -> MediaFilter {
        self.media
    }
    pub fn error(&self) -> Option<&str> {
        self.predicate.as_ref().err().map(String::as_str)
    }
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.refresh();
    }

    pub fn set_media(&mut self, media: MediaFilter) {
        let (body, _) = query_parts(&self.text);
        self.text = body.to_owned();
        for (hidden, token) in [
            (!media.include_images, HIDE_IMAGES),
            (!media.include_audio_video, HIDE_AUDIO_VIDEO),
        ] {
            if hidden {
                if !self.text.is_empty() {
                    self.text.push(' ');
                }
                self.text.push_str(token);
            }
        }
        self.refresh();
    }

    pub fn matches(&self, provider: &Value, model: &Value) -> Result<bool, String> {
        self.matches_group(&[(provider, model)])
    }

    pub fn matches_group(&self, records: &[(&Value, &Value)]) -> Result<bool, String> {
        self.predicate
            .as_ref()
            .map_err(Clone::clone)?
            .matches(records)
    }
}
