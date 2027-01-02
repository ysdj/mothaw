use crate::theme::ThemeTokens;
use eframe::egui::{self, Color32, Margin, RichText, Vec2};

use super::filter::MediaFilter;
use super::model_text::{ModelTextEdit, ModelTextKind};
use super::probe;
use super::{
    Api, Confirm, Providers, Value, describe_table_row, json, model_rate, native_field_label,
    projection, table, table_frame, table_selected_ink, text,
};
use crate::SemiboldText;
use shadcn_egui::icons::lucide;

use crate::kit::{self, TABLE_HEADER_HEIGHT, TABLE_ROW_HEIGHT};
use std::sync::{Arc, Weak};

const PUBLIC_FIELD_LABEL_WIDTH: f32 = 89.;
const PUBLIC_SPEED_ROW_HEIGHT: f32 = 42.;

const ROUTE_PUBLIC_MODEL_ROW_PREFIX: &str = "route-public-model:";

fn route_public_model_row_key(name: &str) -> String {
    format!("{ROUTE_PUBLIC_MODEL_ROW_PREFIX}{name}")
}

/// The selectable order of the route NativeTable: every public-model group
/// row is also selectable, and the keyboard range runs across group rows and
/// route rows alike.
fn route_table_row_keys(
    groups: &[(String, Vec<usize>)],
    routes: &[(&Value, &Value)],
) -> Vec<String> {
    let mut keys = Vec::new();
    for (name, indices) in groups {
        keys.push(route_public_model_row_key(name));
        keys.extend(
            indices
                .iter()
                .map(|index| text(&routes[*index].1["id"]).to_owned()),
        );
    }
    keys
}

#[derive(Default)]
pub(super) struct RouteIndex {
    source: Weak<Value>,
    query: String,
    media: MediaFilter,
    data: Arc<RouteData>,
}

#[derive(Default)]
struct RouteData {
    order: Vec<(usize, usize)>,
    groups: Vec<(String, Vec<usize>)>,
    keys: Vec<String>,
    rows: Vec<RouteRow>,
    hidden_media: super::filter::HiddenMediaCounts,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum RouteRow {
    Group(usize),
    Model(usize),
}

impl RouteIndex {
    fn get(
        &mut self,
        snapshot: &Arc<Value>,
        providers: &[Value],
        query: &str,
        media: MediaFilter,
    ) -> Arc<RouteData> {
        let source = Arc::downgrade(snapshot);
        if self.source.ptr_eq(&source) && self.query == query && self.media == media {
            return self.data.clone();
        }
        let query = super::filter::ModelFilter::new(query);
        let mut order = Vec::new();
        let mut hidden_media = super::filter::HiddenMediaCounts::default();
        for (provider, entry) in providers.iter().enumerate() {
            if let Some(models) = entry["models"].as_array() {
                for model in models {
                    if !media.includes(model) {
                        hidden_media.add(model);
                    }
                }
                order.extend(
                    models
                        .iter()
                        .enumerate()
                        .filter(|(_, model)| media.includes(model))
                        .map(|(model, _)| (provider, model)),
                );
            }
        }
        order.sort_by(|&(p, m), &(q, n)| {
            let left = &providers[p]["models"][m];
            let right = &providers[q]["models"][n];
            text(&left["model_name"])
                .to_lowercase()
                .cmp(&text(&right["model_name"]).to_lowercase())
                .then_with(|| {
                    left["order"]
                        .as_f64()
                        .unwrap_or_default()
                        .total_cmp(&right["order"].as_f64().unwrap_or_default())
                })
                .then_with(|| {
                    text(&providers[p]["display_name"])
                        .to_lowercase()
                        .cmp(&text(&providers[q]["display_name"]).to_lowercase())
                })
                .then_with(|| text(&left["id"]).cmp(text(&right["id"])))
        });
        let routes = route_values(&order, providers);
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        let mut positions = std::collections::HashMap::new();
        for (index, (_, model)) in routes.iter().enumerate() {
            let name = text(&model["model_name"]);
            if name.is_empty() {
                continue;
            }
            let position = *positions.entry(name).or_insert_with(|| {
                groups.push((name.to_owned(), Vec::new()));
                groups.len() - 1
            });
            groups[position].1.push(index);
        }
        let mut error = query.error().map(str::to_owned);
        groups.retain(|(_, indices)| {
            let records = indices
                .iter()
                .map(|&index| routes[index])
                .collect::<Vec<_>>();
            match query.matches_group(&records) {
                Ok(matched) => matched,
                Err(message) => {
                    error = Some(message);
                    false
                }
            }
        });
        if error.is_some() {
            groups.clear();
        }
        let keys = route_table_row_keys(&groups, &routes);
        let mut rows = Vec::with_capacity(keys.len());
        for (group, (_, indices)) in groups.iter().enumerate() {
            rows.push(RouteRow::Group(group));
            rows.extend(indices.iter().copied().map(RouteRow::Model));
        }
        self.source = source;
        self.query = query.text.clone();
        self.media = media;
        self.data = Arc::new(RouteData {
            order,
            groups,
            keys,
            rows,
            hidden_media,
            error,
        });
        self.data.clone()
    }
}

fn route_values<'a>(
    order: &[(usize, usize)],
    providers: &'a [Value],
) -> Vec<(&'a Value, &'a Value)> {
    order
        .iter()
        .map(|&(p, m)| (&providers[p], &providers[p]["models"][m]))
        .collect()
}

#[cfg(test)]
mod route_row_style_tests {
    use super::{route_public_model_row_key, route_table_row_keys};

    #[test]
    fn boolean_queries_and_exclusions_apply_to_whole_public_groups() {
        use std::sync::Arc;
        let snapshot = Arc::new(serde_json::json!({"providers":[
            {"display_name":"Alpha", "models":[
                {"id":"a","model_name":"B","upstream_model":"C"},
                {"id":"c","model_name":"E","upstream_model":"other"}
            ]},
            {"display_name":"Beta", "models":[
                {"id":"b","model_name":"B","upstream_model":"D-mini"}
            ]}
        ]}));
        let mut index = super::RouteIndex::default();
        for (query, expected) in [
            ("((C OR D) AND B)", vec!["route-public-model:B", "a", "b"]),
            ("-mini", vec!["route-public-model:E", "c"]),
            ("glob:C AND B", vec!["route-public-model:B", "a", "b"]),
            ("re:^C$ AND B", vec!["route-public-model:B", "a", "b"]),
            ("expr: 1", vec![]),
            ("re:[", vec![]),
        ] {
            let list = index.get(
                &snapshot,
                snapshot["providers"].as_array().unwrap(),
                query,
                super::MediaFilter::default(),
            );
            assert_eq!(list.keys, expected, "{query}");
            assert_eq!(list.error.is_some(), query == "expr: 1" || query == "re:[");
        }
    }

    #[test]
    fn media_filters_show_all_by_default_and_refresh_the_cached_rows() {
        let snapshot = std::sync::Arc::new(serde_json::json!({"providers":[{"models":[
            {"id":"chat","model_name":"chat","model_info_extra":{"mode":"chat"}},
            {"id":"image","model_name":"image","serves_images":true},
            {"id":"video","model_name":"video","serves_video":true,"serves_images":true},
            {"id":"speech","model_name":"speech","serves_audio":true},
            {"id":"transcribe","model_name":"transcribe","model_info_extra":{"mode":"audio_transcription"}},
            {"id":"vision","model_name":"vision","model_info_extra":{"mode":"chat"},"supports_vision":true}
        ]}]}));
        let mut index = super::RouteIndex::default();
        let mut media = super::MediaFilter::default();
        let providers = snapshot["providers"].as_array().unwrap();
        assert_eq!(index.get(&snapshot, providers, "", media).order.len(), 6);
        assert_eq!(
            index.get(&snapshot, providers, "image", media).keys.len(),
            2
        );
        media.include_images = false;
        assert_eq!(index.get(&snapshot, providers, "", media).order.len(), 5);
        assert_eq!(
            index
                .get(&snapshot, providers, "", media)
                .hidden_media
                .images,
            1
        );
        assert!(
            index
                .get(&snapshot, providers, "image", media)
                .rows
                .is_empty()
        );
        media.include_audio_video = false;
        let hidden = index.get(&snapshot, providers, "", media);
        assert_eq!(hidden.order.len(), 2);
        assert_eq!(hidden.hidden_media.images, 1);
        assert_eq!(hidden.hidden_media.audio, 2);
        assert_eq!(hidden.hidden_media.video, 1);
        media.include_images = true;
        assert_eq!(index.get(&snapshot, providers, "", media).order.len(), 3);
        assert_eq!(
            index.get(&snapshot, providers, "image", media).keys.len(),
            2
        );
        media.include_audio_video = true;
        assert_eq!(index.get(&snapshot, providers, "", media).order.len(), 6);
        media.include_images = false;
        assert_eq!(index.get(&snapshot, providers, "", media).order.len(), 5);
    }

    #[test]
    fn filter_keeps_whole_groups_and_uses_the_current_snapshot() {
        use std::sync::Arc;
        let mut index = super::RouteIndex::default();
        let mut snapshot = Arc::new(serde_json::json!({"revision": 1, "providers":[
            {"display_name":"Alpha", "models":[
                {"model_name":"A", "id":"a", "order": 0.1},
                {"model_name":"B", "id":"b", "order": 0}
            ]},
            {"display_name":"中转", "models":[
                {"model_name":"A", "id":"c", "upstream_model":"Other", "order": -1}
            ]}
        ]}));
        let get = |index: &mut super::RouteIndex, source: &Arc<serde_json::Value>, query: &str| {
            index.get(
                source,
                source["providers"].as_array().unwrap(),
                query,
                super::MediaFilter::default(),
            )
        };
        let data = get(&mut index, &snapshot, "中转");
        assert_eq!(data.keys, ["route-public-model:A", "c", "a"]);
        assert!(Arc::ptr_eq(&data, &get(&mut index, &snapshot, "中转")));
        assert_eq!(get(&mut index, &snapshot, " OTHer ").keys, data.keys);
        assert!(get(&mut index, &snapshot, "missing").rows.is_empty());
        assert_eq!(get(&mut index, &snapshot, "").rows.len(), 5);
        Arc::make_mut(&mut snapshot)["providers"][0]["models"][0]["order"] = (-2).into();
        let latest = get(&mut index, &snapshot, "");
        assert_eq!(&latest.keys[1..3], ["a", "c"]);
    }

    #[test]
    fn route_table_row_order_includes_group_headers_before_their_routes() {
        let rows = [
            (serde_json::json!({}), serde_json::json!({"id": "route-1"})),
            (serde_json::json!({}), serde_json::json!({"id": "route-2"})),
        ];
        let routes = rows.each_ref().map(|(provider, model)| (provider, model));
        let groups = vec![
            ("public-a".to_owned(), vec![0]),
            ("public-b".to_owned(), vec![1]),
        ];
        assert_eq!(
            route_table_row_keys(&groups, &routes),
            [
                route_public_model_row_key("public-a"),
                "route-1".to_owned(),
                route_public_model_row_key("public-b"),
                "route-2".to_owned(),
            ]
        );
    }

    #[test]
    fn route_table_shift_selection_spans_group_headers_and_routes() {
        let groups = vec![
            ("public-a".to_owned(), vec![0]),
            ("public-b".to_owned(), vec![1]),
        ];
        let rows = [
            (serde_json::json!({}), serde_json::json!({"id": "route-1"})),
            (serde_json::json!({}), serde_json::json!({"id": "route-2"})),
        ];
        let routes = rows.each_ref().map(|(provider, model)| (provider, model));
        let order = route_table_row_keys(&groups, &routes);
        let mut selection = super::table::Selection::default();
        selection.sync(&route_public_model_row_key("public-a"));
        let active = selection.click(
            &order,
            "route-2",
            eframe::egui::Modifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(active, "route-2");
        assert_eq!(selection.selected.len(), order.len());
    }
}

#[derive(Clone)]
struct PendingRouteAdd {
    request: u64,
    provider_id: String,
    name: String,
    added_id: Option<String>,
}

fn pending_route_add_id() -> egui::Id {
    egui::Id::new("providers-route-add-pending")
}

pub(super) fn model_text_footer(
    ui: &mut egui::Ui,
    english: bool,
    saving: bool,
    save_enabled: bool,
) -> (bool, bool) {
    let mut close_clicked = false;
    let mut save_clicked = false;
    egui::Frame::NONE
        .fill(ui.tokens().background)
        .inner_margin(Margin {
            left: 20,
            right: 20,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 30.),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.;
                    save_clicked = kit::Button::primary(if english {
                        "Save and Close"
                    } else {
                        "保存并关闭"
                    })
                    .enabled(!saving && save_enabled)
                    .busy(saving)
                    .show(ui)
                    .clicked();
                    close_clicked =
                        kit::Button::secondary(if english { "Close" } else { "关闭" })
                            .enabled(!saving)
                            .show(ui)
                            .clicked();
                },
            );
        });
    (close_clicked, save_clicked)
}

#[derive(Default)]
pub(super) struct RouteEditState {
    pub(super) target: String,
    pub(super) name: String,
    pub(super) name_base: String,
    pub(super) upstream: String,
    pub(super) upstream_base: String,
    pub(super) order: String,
    pub(super) order_base: String,
    pub(super) concurrency: String,
    pub(super) concurrency_base: String,
    pub(super) remark: ModelTextEdit,
    pub(super) error: Option<String>,
}

#[derive(Clone, Copy)]
struct RouteDrag {
    from: usize,
    to: usize,
    origin_y: f32,
}

#[derive(Default)]
pub(super) struct PublicEditState {
    target: String,
    name: String,
    name_base: String,
    context: String,
    context_base: String,
    description: ModelTextEdit,
    drag: Option<RouteDrag>,
    pending_public_name: String,
}

impl PublicEditState {
    fn sync(&mut self, name: &str, context: Option<u64>, description: &str) {
        if self.target != name {
            self.pending_public_name.clear();
            self.drag = None;
            self.target = name.to_owned();
            self.name = name.to_owned();
            self.name_base = name.to_owned();
            self.context = context.map(|value| value.to_string()).unwrap_or_default();
            self.context_base = self.context.clone();
            self.description.reset(description);
            return;
        }
        if self.name == self.name_base && self.name_base != name {
            self.name = name.to_owned();
            self.name_base = name.to_owned();
        }
        let context = context.map(|value| value.to_string()).unwrap_or_default();
        if self.context == self.context_base && self.context_base != context {
            self.context.clone_from(&context);
            self.context_base = context;
        }
        self.description.sync(description);
    }
}

// Public settings apply to the exact alias, including routes hidden by a
// media filter. Keep the inspector, deletion warning and reorder controls
// on the same group as the gateway.
#[derive(Default)]
struct PublicGroup {
    count: usize,
    custom: Option<u64>,
}

fn public_group(providers: &[Value], public_name: &str) -> PublicGroup {
    let mut group = PublicGroup::default();
    for model in providers
        .iter()
        .flat_map(|p| p["models"].as_array().into_iter().flatten())
    {
        if text(&model["model_name"]) == public_name {
            group.count += 1;
            if let Some(limit) = public_context_tokens(model, "max_input_tokens").filter(|v| *v > 0)
            {
                group.custom = Some(group.custom.map_or(limit, |old| old.min(limit)));
            }
        }
    }
    group
}

pub(super) fn context_labels(
    providers: &[Value],
    contexts: &Value,
    name: &str,
    en: bool,
) -> (String, String) {
    let record = public_context_record(contexts, name);
    let fallback = record.and_then(|v| public_context_tokens(v, "context_window"));
    let recommended = record
        .and_then(|v| public_context_tokens(v, "recommended_context_window"))
        .or(fallback);
    (
        public_tokens_text(public_group(providers, name).custom.or(fallback), en),
        public_tokens_text(recommended, en),
    )
}

pub(super) fn public_model_description(providers: &[Value], public_name: &str) -> String {
    let mut descriptions = Vec::new();
    for provider in providers {
        for model in provider["models"].as_array().into_iter().flatten() {
            if text(&model["model_name"]) != public_name {
                continue;
            }
            let description = text(&model["description"]);
            if !description.is_empty() && !descriptions.contains(&description) {
                descriptions.push(description);
            }
        }
    }
    descriptions.join("\n")
}

impl RouteEditState {
    pub(super) fn sync(&mut self, provider_id: &str, model: &Value, inherited_concurrency: u64) {
        let target = format!("{provider_id}\x1f{}", text(&model["id"]));
        if self.target != target {
            self.target = target;
            let name = text(&model["model_name"]).to_owned();
            let upstream = text(&model["upstream_model"]).to_owned();
            let order = model["manual_order"]
                .as_f64()
                .or_else(|| model["effective_order"].as_f64())
                .or_else(|| model["order"].as_f64())
                .map(display_number)
                .unwrap_or_default();
            let concurrency = model["max_concurrency"]
                .as_u64()
                .map(|value| value.to_string())
                .unwrap_or_else(|| inherited_concurrency.to_string());
            self.name.clone_from(&name);
            self.name_base = name;
            self.upstream.clone_from(&upstream);
            self.upstream_base = upstream;
            self.order.clone_from(&order);
            self.order_base = order;
            self.concurrency.clone_from(&concurrency);
            self.concurrency_base = concurrency;
            self.remark.reset(text(&model["remark"]));
            self.error = None;
            return;
        }
        let name = text(&model["model_name"]).to_owned();
        if self.name == self.name_base && self.name_base != name {
            self.name.clone_from(&name);
            self.name_base = name;
        }
        let upstream = text(&model["upstream_model"]).to_owned();
        if self.upstream == self.upstream_base && self.upstream_base != upstream {
            self.upstream.clone_from(&upstream);
            self.upstream_base = upstream;
        }
        let order = model["manual_order"]
            .as_f64()
            .or_else(|| model["effective_order"].as_f64())
            .map(display_number)
            .unwrap_or_default();
        if self.order == self.order_base && self.order_base != order {
            self.order.clone_from(&order);
            self.order_base = order;
        }
        let concurrency = model["max_concurrency"]
            .as_u64()
            .map(|value| value.to_string())
            .unwrap_or_else(|| inherited_concurrency.to_string());
        if self.concurrency == self.concurrency_base && self.concurrency_base != concurrency {
            self.concurrency.clone_from(&concurrency);
            self.concurrency_base = concurrency;
        }
        self.remark.sync(text(&model["remark"]));
    }
}

fn route_provider_key_state(key: &Value) -> Option<(String, String)> {
    let id = text(&key["id"]).trim();
    let name = if text(&key["name"]).trim().is_empty() {
        text(&key["api_key_name"]).trim()
    } else {
        text(&key["name"]).trim()
    };
    (!id.is_empty() && !name.is_empty()).then(|| (id.to_owned(), name.to_owned()))
}

fn route_model_key_state(model: &Value, provider: &Value) -> Option<(String, String)> {
    let states = provider["key_states"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let key_id = text(&model["provider_key_id"]).trim();
    if let Some(found) = states
        .iter()
        .filter_map(route_provider_key_state)
        .find(|(id, _)| id == key_id)
    {
        return Some(found);
    }
    let key_name = text(&model["api_key_name"]).trim();
    if key_name.is_empty() {
        return None;
    }
    let mut matches = states
        .iter()
        .filter_map(route_provider_key_state)
        .filter(|(_, name)| name == key_name);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn selected_route_key_state(states: &[Value], selected_key: &str) -> Option<(String, String)> {
    let selected_id = selected_key
        .strip_prefix("custom:")
        .or_else(|| selected_key.strip_prefix("orphan:"))
        .unwrap_or(selected_key);
    states
        .iter()
        .filter_map(route_provider_key_state)
        .find(|(id, _)| id == selected_key || id == selected_id)
}

fn unique_route_model_name(existing: &[String], base: &str) -> String {
    let taken: Vec<String> = existing
        .iter()
        .map(|name| name.trim().to_lowercase())
        .collect();
    let mut candidate = base.trim().to_owned();
    if !taken.iter().any(|name| name == &candidate.to_lowercase()) {
        return candidate;
    }
    let base = candidate.trim().to_owned();
    let mut suffix = 2u64;
    loop {
        candidate = format!("{base}{suffix}");
        if !taken.iter().any(|name| name == &candidate.to_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn added_route_id(value: &Value) -> Option<String> {
    value
        .pointer("/action_summary/added_rows/0/id")
        .or_else(|| value.pointer("/result/action_summary/added_rows/0/id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

impl Providers {
    pub(super) fn open_public_model(
        &mut self,
        api: &mut Api,
        providers: &[Value],
        public_name: &str,
        route_id: &str,
    ) {
        let media = self.route_search.media();
        if !self.route_search.is_empty()
            && !self
                .route_index
                .get(
                    &api.live_snapshot(),
                    providers,
                    &self.route_search.text,
                    media,
                )
                .groups
                .iter()
                .any(|(name, _)| name == public_name)
        {
            self.route_search.clear();
            self.route_search.set_media(media);
        }
        self.selected_public = public_name.to_owned();
        self.selected_model.clear();
        self.selected_models.clear();
        self.public_return_model = route_id.to_owned();
        self.route_rows.clear();
        self.open_routes = true;
    }

    fn select_route_table_key(
        &mut self,
        key: &str,
        routes: &[(&Value, &Value)],
        groups: &[(String, Vec<usize>)],
    ) {
        if key.is_empty() {
            return;
        }
        if let Some(public_name) = key.strip_prefix(ROUTE_PUBLIC_MODEL_ROW_PREFIX) {
            let Some((name, indices)) = groups.iter().find(|(name, _)| name == public_name) else {
                return;
            };
            self.selected_public.clone_from(name);
            self.selected_model.clear();
            self.public_return_model.clear();
            if let Some(first) = indices.first() {
                self.selected_provider = text(&routes[*first].0["id"]).to_owned();
            }
            return;
        }
        let Some((provider, _)) = routes.iter().find(|(_, model)| text(&model["id"]) == key) else {
            return;
        };
        self.selected_model = key.to_owned();
        self.selected_provider = text(&provider["id"]).to_owned();
        self.provider_source_model.clear();
        self.provider_source_routes = false;
        self.selected_public.clear();
        self.selected_models.clear();
        self.selected_models.insert(key.to_owned());
    }

    fn poll_pending_route_add(&mut self, ctx: &egui::Context, api: &mut Api, providers: &[Value]) {
        let key = pending_route_add_id();
        let Some(mut pending) = ctx.data(|data| data.get_temp::<PendingRouteAdd>(key)) else {
            return;
        };
        if pending.added_id.is_none() {
            let Some(reply) = api.take(pending.request) else {
                return;
            };
            match reply {
                Ok(value) => {
                    pending.added_id = Some(added_route_id(&value).unwrap_or_default());
                    ctx.data_mut(|data| data.insert_temp(key, pending.clone()));
                }
                Err(_) => {
                    ctx.data_mut(|data| data.remove::<PendingRouteAdd>(key));
                    self.pending_model_name.clear();
                    return;
                }
            }
        }
        let Some(added_id) = pending.added_id.as_deref() else {
            return;
        };
        let matched = if added_id.is_empty() {
            if api.loading {
                return;
            }
            providers.iter().find_map(|provider| {
                if text(&provider["id"]) != pending.provider_id {
                    return None;
                }
                provider["models"]
                    .as_array()?
                    .iter()
                    .find(|model| text(&model["model_name"]) == pending.name)
                    .map(|model| (provider, model))
            })
        } else {
            providers.iter().find_map(|provider| {
                if text(&provider["id"]) != pending.provider_id {
                    return None;
                }
                provider["models"]
                    .as_array()?
                    .iter()
                    .find(|model| text(&model["id"]) == added_id)
                    .map(|model| (provider, model))
            })
        };
        if let Some((provider, model)) = matched {
            self.selected_provider = text(&provider["id"]).to_owned();
            self.selected_model = text(&model["id"]).to_owned();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
            self.selected_models.clear();
            self.selected_models.insert(self.selected_model.clone());
            self.selected_public.clear();
            self.public_return_model.clear();
            self.pending_model_name.clear();
            ctx.data_mut(|data| data.remove::<PendingRouteAdd>(key));
            return;
        }
        // Keep waiting while the post-dispatch snapshot is in flight.  If the
        // read has settled without this provider/model, the write did not land
        // in the document and there is no row left to select.
        if !api.loading {
            self.pending_model_name.clear();
            ctx.data_mut(|data| data.remove::<PendingRouteAdd>(key));
        }
    }

    pub(super) fn routes_workspace(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        providers: &[Value],
    ) {
        let english = api.english();
        let data = self.route_index.get(
            &api.live_snapshot(),
            providers,
            &self.route_search.text,
            self.route_search.media(),
        );
        let routes = route_values(&data.order, providers);
        let context = ui.ctx().clone();
        self.poll_pending_route_add(&context, api, providers);
        let route_add_pending = context.data(|data| {
            data.get_temp::<PendingRouteAdd>(pending_route_add_id())
                .is_some()
        });
        let (all_relay_accounts, relay_stations_snapshot) =
            self.relay_projection.refresh(&api.snapshot);
        if !self.selected_public.is_empty()
            && !routes
                .iter()
                .any(|(_, model)| text(&model["model_name"]) == self.selected_public)
        {
            let renamed = self.public_edit.pending_public_name.clone();
            if !renamed.is_empty()
                && routes
                    .iter()
                    .any(|(_, model)| text(&model["model_name"]) == renamed)
            {
                self.selected_public = renamed;
            } else {
                self.selected_public.clear();
            }
            self.public_edit.pending_public_name.clear();
        }
        if !self.selected_model.is_empty()
            && !routes
                .iter()
                .any(|(_, model)| text(&model["id"]) == self.selected_model)
        {
            self.selected_model.clear();
        }
        let groups = &data.groups;
        let route_row_keys = &data.keys;
        if !self.selected_public.is_empty()
            && !groups.iter().any(|(name, _)| name == &self.selected_public)
        {
            self.selected_public.clear();
        }
        if !self.selected_model.is_empty() && !route_row_keys.contains(&self.selected_model) {
            self.selected_model.clear();
            self.selected_models.clear();
        }
        if !route_add_pending
            && self.selected_public.is_empty()
            && self.selected_model.is_empty()
            && let Some(&first) = groups.first().and_then(|(_, indices)| indices.first())
        {
            self.select_route_table_key(text(&routes[first].1["id"]), &routes, groups);
        }

        let active_route_row_key = if !self.selected_public.is_empty() {
            route_public_model_row_key(&self.selected_public)
        } else {
            self.selected_model.clone()
        };
        self.route_rows.sync(&active_route_row_key);
        let selected_route_index = routes
            .iter()
            .position(|(_, model)| text(&model["id"]) == self.selected_model);
        let active_group = selected_route_index.and_then(|selected| {
            groups
                .iter()
                .find(|(_, indices)| indices.contains(&selected))
        });
        let active_group_index = selected_route_index.and_then(|selected| {
            active_group
                .and_then(|(_, indices)| indices.iter().position(|index| *index == selected))
        });
        let complete = active_group.is_some_and(|(name, members)| {
            self.route_search.media() == MediaFilter::default()
                || public_group(providers, name).count == members.len()
        });
        let can_move_up = complete && active_group_index.is_some_and(|index| index > 0);
        let can_move_down = complete
            && active_group_index.is_some_and(|index| {
                active_group.is_some_and(|(_, indices)| index + 1 < indices.len())
            });
        let move_plan = |delta: isize| -> Option<(String, Vec<String>, String)> {
            let selected = selected_route_index?;
            let group = active_group?;
            let current = group.1.iter().position(|index| *index == selected)?;
            let target = current.checked_add_signed(delta)?;
            if target >= group.1.len() {
                return None;
            }
            let mut ordered = group.1.clone();
            ordered.swap(current, target);
            Some((
                text(&routes[selected].1["model_name"]).to_owned(),
                ordered
                    .into_iter()
                    .map(|index| text(&routes[index].1["id"]).to_owned())
                    .collect(),
                text(&routes[selected].1["id"]).to_owned(),
            ))
        };

        let mobile = crate::mobile::active(ui.ctx());
        let mut next_detail = self.mobile_route_detail;
        if mobile {
            if active_route_row_key.is_empty() {
                self.mobile_route_detail = false;
            }
            let labels = if english {
                ["Routes", "Details"]
            } else {
                ["路由", "详情"]
            };
            next_detail = super::mobile_pane_tabs(
                ui,
                usize::from(self.mobile_route_detail),
                labels,
                [true, !active_route_row_key.is_empty()],
            ) == 1;
            ui.add_space(4.);
        }
        let row_height = if mobile {
            crate::mobile::TARGET
        } else {
            TABLE_ROW_HEIGHT
        };
        let tool_size = if mobile {
            crate::mobile::TARGET
        } else {
            kit::TOOL_SIZE
        };
        let panes = if mobile {
            let size = ui.available_size();
            kit::WorkspaceLayout {
                list: size,
                inspector: size,
                stacked: true,
            }
        } else {
            kit::WorkspaceLayout::new(ui.available_size())
        };
        ui.with_layout(panes.layout(), |ui| {
            ui.spacing_mut().item_spacing.x = 0.;
            if panes.stacked { ui.spacing_mut().item_spacing.y = 0.; }
            if !mobile || !self.mobile_route_detail {
            ui.allocate_ui_with_layout(
                panes.list,
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), tool_size),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 0.;
                            if !mobile {
                                ui.label(
                                    egui::RichText::new(if english { "Routes" } else { "路由" })
                                        .semibold(),
                                );
                                ui.add_space(6.);
                            }
                            let count = data.rows.len() - groups.len();
                            let mut summary = if english { format!("{count} in {} groups", groups.len()) } else { format!("{count} 条 · {} 组", groups.len()) };
                            let hidden = &data.hidden_media;
                            let hidden_total = hidden.images + hidden.audio + hidden.video;
                            if hidden_total > 0 {
                                let types = if english {
                                    [
                                        (hidden.images, "images"),
                                        (hidden.audio, "audio"),
                                        (hidden.video, "video"),
                                    ]
                                    .into_iter()
                                    .filter(|(count, _)| *count > 0)
                                    .map(|(count, kind)| format!("{count} {kind}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                                } else {
                                    [
                                        (hidden.images, "生图"),
                                        (hidden.audio, "音频"),
                                        (hidden.video, "视频"),
                                    ]
                                    .into_iter()
                                    .filter(|(count, _)| *count > 0)
                                    .map(|(count, kind)| format!("{count} 个{kind}"))
                                    .collect::<Vec<_>>()
                                    .join("、")
                                };
                                summary.push_str(if english { " · hidden " } else { " · 隐藏 " });
                                summary.push_str(&types);
                            }
                            let tools_width = 5. * tool_size + 4. * 4.;
                            let room = (ui.available_width() - tools_width - 8.).max(0.);
                            if room > 32. {
                                let (rect, response) = ui.allocate_exact_size(Vec2::new(room, 22.), egui::Sense::hover());
                                if kit::truncated_line(ui, rect, &summary, egui::FontId::proportional(12.), ui.tokens().muted_foreground) {
                                    kit::tooltip(ui, &response, &summary);
                                }
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.;
                                    if super::workbench_tool(ui, &lucide::LOCATE_FIXED,
                                        if english { "Show selection" } else { "定位选中项" }, !active_route_row_key.is_empty()).clicked() {
                                        self.route_rows.reveal_active();
                                    }
                                    if super::workbench_tool(ui, &lucide::ARROW_DOWN, if english { "Move down" } else { "下移" }, can_move_down).clicked()
                                        && let Some((public_model, route_ids, moved_id)) = move_plan(1)
                                    {
                                        self.pending.push(api.dispatch_live(
                        "routes.reorder_group",
                        json!({"public_model":public_model,"route_ids":route_ids,"moved_id":moved_id}),
                    ));
                                    }
                                    if super::workbench_tool(ui, &lucide::ARROW_UP, if english { "Move up" } else { "上移" }, can_move_up).clicked()
                                        && let Some((public_model, route_ids, moved_id)) = move_plan(-1)
                                    {
                                        self.pending.push(api.dispatch_live(
                        "routes.reorder_group",
                        json!({"public_model":public_model,"route_ids":route_ids,"moved_id":moved_id}),
                    ));
                                    }
                                    // Shift and Command can highlight several rows. The inspector and
                                    // delete action both own the active row, not the highlighted range.
                                    if let Some(target) = RouteDelete::active(&self.selected_public, selected_route_index, &routes)
                                        && super::workbench_tool(ui, &lucide::MINUS, target.label(english), true).clicked()
                                    {
                                        self.confirm = Some(target.confirm(providers, english));
                                    }
                                    let route_add_pending = ui.ctx().data(|data| {
                                        data.get_temp::<PendingRouteAdd>(pending_route_add_id())
                                            .is_some()
                                    });
                                    if !providers.is_empty()
                                        && !route_add_pending
                                        && super::workbench_tool(ui, &lucide::PLUS, if english { "Add route" } else { "添加路由" }, true).clicked()
                                    {
                                        let target_provider = selected_route_index
                                            .and_then(|index| {
                                                providers.iter().find(|provider| {
                                                    text(&provider["id"])
                                                        == text(&routes[index].0["id"])
                                                })
                                            })
                                            .or_else(|| {
                                                providers.iter().find(|provider| {
                                                    text(&provider["id"]) == self.selected_provider
                                                })
                                            })
                                            .unwrap_or(&providers[0]);
                                        let target_provider_id =
                                            text(&target_provider["id"]).to_owned();
                                        let public_name = if !self.selected_public.is_empty() {
                                            self.selected_public.trim().to_owned()
                                        } else {
                                            selected_route_index
                                                .map(|index| {
                                                    text(&routes[index].1["model_name"]).to_owned()
                                                })
                                                .unwrap_or_default()
                                        };
                                        let existing_names: Vec<String> = target_provider["models"]
                                            .as_array()
                                            .into_iter()
                                            .flatten()
                                            .map(|model| {
                                                let public = text(&model["model_name"]);
                                                if public.trim().is_empty() {
                                                    text(&model["name"]).to_owned()
                                                } else {
                                                    public.to_owned()
                                                }
                                            })
                                            .collect();
                                        let name = if public_name.trim().is_empty() {
                                            unique_route_model_name(
                                                &existing_names,
                                                if english { "New model" } else { "新建模型" },
                                            )
                                        } else {
                                            public_name.trim().to_owned()
                                        };
                                        let key_states = target_provider["key_states"]
                                            .as_array()
                                            .map(Vec::as_slice)
                                            .unwrap_or_default();
                                        let inherited_key = selected_route_index
                                            .filter(|index| {
                                                text(&routes[*index].0["id"]) == target_provider_id
                                            })
                                            .and_then(|index| {
                                                route_model_key_state(
                                                    routes[index].1,
                                                    target_provider,
                                                )
                                            })
                                            .or_else(|| {
                                                selected_route_key_state(
                                                    key_states,
                                                    &self.selected_key,
                                                )
                                            })
                                            .or_else(|| {
                                                key_states
                                                    .first()
                                                    .and_then(route_provider_key_state)
                                            });
                                        let mut model = json!({
                                            "name": name,
                                            "upstream_model": public_name.trim(),
                                            "enabled": false,
                                            "order": 0,
                                        });
                                        if let Some((key_id, key_name)) = inherited_key {
                                            model["provider_key_id"] = json!(key_id);
                                            model["api_key_name"] = json!(key_name);
                                        }
                                        let request = api.dispatch_live(
                                            "model.add",
                                            json!({
                                                "provider_id": target_provider_id,
                                                "model": model,
                                            }),
                                        );
                                        ui.ctx().data_mut(|data| {
                                            data.insert_temp(
                                                pending_route_add_id(),
                                                PendingRouteAdd {
                                                    request,
                                                    provider_id: target_provider_id.clone(),
                                                    name: name.clone(),
                                                    added_id: None,
                                                },
                                            );
                                        });
                                        self.route_search.clear();
                                        self.sync_media_filters(ui.ctx(), MediaFilter::default());
                                        self.selected_provider = target_provider_id;
                                        self.selected_public.clear();
                                        self.selected_model.clear();
                                        self.selected_models.clear();
                                        self.public_return_model.clear();
                                        self.pending_model_name.clear();
                                    }
                                },
                            );
                        },
                    );
                    let table_width = ui.available_width();
                    let table_height = if mobile {
                        (ui.available_height().max(0.)).min(
                            TABLE_HEADER_HEIGHT
                                + (data.rows.len() as f32 * row_height).max(96.)
                                + 2.,
                        )
                    } else {
                        ui.available_height().max(160.)
                    };
                    table_frame(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.;
                        let width = (table_width - 2.).max(if mobile { 0. } else { 240. });
                        ui.set_min_width(width);
                        ui.set_max_width(width);
                        ui.set_min_height((table_height - 2.).max(if mobile { 0. } else { 120. }));
                        let available_columns = ui.available_width().max(1.);
                        // Leave room for signed decimal orders, cell padding and the floating scrollbar.
                        let minimums = [150., 96., 176., 80.];
                        let minimum_total: f32 = minimums.iter().sum();
                        let order_width = 80.;
                        let columns = if mobile {
                            [available_columns - order_width, 0., 0., order_width]
                        } else if available_columns > minimum_total {
                            let slack = available_columns - minimum_total;
                            let key_extra = (slack * 0.68).ceil();
                            let upstream = minimums[0] + slack - key_extra;
                            let provider = minimums[1];
                            let key = minimums[2] + key_extra;
                            [
                                upstream,
                                provider,
                                key,
                                (available_columns - upstream - provider - key).max(1.),
                            ]
                        } else {
                            let share = (available_columns - minimums[3]) / (minimum_total - minimums[3]);
                            let first = (minimums[0] * share).floor().max(1.);
                            let second = (minimums[1] * share).floor().max(if english { 72. } else { 58. });
                            let third = available_columns - first - second - minimums[3];
                            [first, second, third, minimums[3]]
                        };
                        let labels = if english { ["Upstream model", "Provider", "Key name", "Order"] } else { ["上游模型", "供应商", "密钥名", "顺序"] };
                        let header = if mobile {
                            kit::table_header(ui, available_columns, [(if english { "Route" } else { "路由" }, columns[0]), (labels[3], columns[3])])
                        } else {
                            kit::table_header(ui, available_columns, labels.into_iter().zip(columns))
                        };
                        let first_right = header.left() + columns[0];
                        let second_right = first_right + columns[1];
                        let third_right = second_right + columns[2];
                        let body_height = (table_height - TABLE_HEADER_HEIGHT - 2.).max(if mobile { 0. } else { 100. });
                        if groups.is_empty() {
                            if let Some(error) = &data.error {
                                ui.colored_label(ui.tokens().destructive, error);
                                return;
                            }
                            let label = match (self.route_search.is_empty(), english) {
                                (true,true) => "No routes configured", (true,false) => "尚未配置路由",
                                (false,true) => "No matching routes", (false,false) => "没有匹配的路由",
                            };
                            kit::empty_state(ui, label, false);
                            return;
                        }
                        crate::scroll::PersistentVertical::new()
                            .id_salt("routes-master-list")
                            .auto_shrink([false, false])
                            .min_scrolled_height(body_height)
                            .max_height(body_height)
                            .show_rows(ui, row_height, data.rows.len(), |ui, visible| {
                                if let Some(next) = self.route_rows.keyboard(ui, route_row_keys, "route-table") {
                                    self.select_route_table_key(&next, &routes, groups);
                                }
                                self.route_rows.reveal_virtual(ui, route_row_keys, visible.start, row_height);
                                let mut credentials = std::collections::HashMap::new();
                                for row in visible {
                                    let key = &route_row_keys[row];
                                    let selection = self.route_rows.row_selection(key);
                                    let selected = selection.is_selected();
                                    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_height), egui::Sense::click());
                                    kit::row_background(ui, &response, selection, matches!(data.rows[row], RouteRow::Group(_)));
                                    match data.rows[row] {
                                        RouteRow::Group(group) => {
                                            let name = &groups[group].0;
                                            describe_table_row(&response, selected, name);
                                            if kit::truncated_line(ui, rect.shrink2(Vec2::new(8.,0.)), name, crate::semibold_font(crate::UI_FONT_SIZE), table_selected_ink(ui,selected)) {
                                                kit::tooltip(ui,&response,name);
                                            }
                                        }
                                        RouteRow::Model(index) => {
                                            let (provider, model) = routes[index];
                                        let upstream = text(&model["upstream_model"]);
                                        let provider_name = text(&provider["display_name"]);
                                        let (accounts, rows, slots) = credentials
                                            .entry(text(&provider["id"]))
                                            .or_insert_with(|| {
                                                let accounts = projection::provider_accounts(
                                                    provider,
                                                    &all_relay_accounts,
                                                    &relay_stations_snapshot,
                                                );
                                                let rows = projection::provided_rows(provider, &accounts, english);
                                                (accounts, rows, projection::key_slots(provider))
                                            });
                                        let credential = projection::model_key_label(
                                            model, slots, rows, accounts, english,
                                        );
                                            let order = route_order_text(model, slots, rows);
                                            describe_table_row(&response, selected, format!("{upstream}, {provider_name}, {credential}, {order}"));
                                            let color = table::ink(ui, selected, provider["enabled"] == false || model["enabled"] == false, false);
                                            if mobile {
                                                let names = egui::Rect::from_x_y_ranges((rect.left() + 10.)..=(first_right - 4.), rect.y_range());
                                                let (top, bottom) = names.split_top_bottom_at_y(rect.center().y);
                                                let mut clipped = kit::truncated_line(ui, top, upstream, crate::medium_font(crate::UI_FONT_SIZE), color);
                                                let provider_and_key = if credential.is_empty() {
                                                    provider_name.to_owned()
                                                } else {
                                                    format!("{provider_name} / {credential}")
                                                };
                                                clipped |= kit::truncated_line(ui, bottom, &provider_and_key, egui::FontId::proportional(kit::CAPTION_SIZE), ui.tokens().muted_foreground);
                                                if clipped && response.hover_pos().is_some_and(|pos| names.contains(pos)) {
                                                    response.clone().on_hover_text_at_pointer(format!("{upstream}\n{provider_and_key}"));
                                                }
                                                table::cell(ui, &response, first_right + 8., rect.right(), &order, color);
                                            } else {
                                                for (x, end, value) in [
                                                    (rect.left()+18., first_right, upstream), (first_right+8., second_right, provider_name),
                                                    (second_right+8.,third_right,credential.as_str()), (third_right+8.,rect.right(),order.as_str()),
                                                ] { table::cell(ui, &response, x, end, value, color); }
                                            }
                                        }
                                    }
                                    if self.route_rows.row(ui, &response, key, "route-table") {
                                        let next = self.route_rows.click(route_row_keys, key, table::click_modifiers(ui));
                                        self.select_route_table_key(&next, &routes, groups);
                                        if mobile {
                                            next_detail = true;
                                            ui.ctx().request_repaint();
                                        }
                                    }
                                }
                            });
                    });
                },
            );
            }
            if !mobile {
                ui.add_space(kit::PANEL_GAP);
            }
            if !mobile || self.mobile_route_detail {
            ui.allocate_ui_with_layout(
                panes.inspector,
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    if !self.selected_public.is_empty() {
                        let public_name = self.selected_public.clone();
                        let indices = groups
                            .iter()
                            .find(|(name, _)| name == &public_name)
                            .map(|(_, indices)| indices.clone())
                            .unwrap_or_default();
                        let height = ui.available_height();
                        let width = ui.available_width();
                        crate::scroll::PersistentVertical::new()
                            .id_salt(("public-inspector", &public_name))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                // Give the nested, virtualized speed list a finite viewport.
                                ui.set_max_size(Vec2::new(width, height.max(316.)));
                                self.public_model_inspector(
                            ui,
                            api,
                            &public_name,
                            &indices,
                            &routes,
                            &all_relay_accounts,
                            &relay_stations_snapshot,
                            english,
                        );
                            });
                    } else if let Some(&(provider, model)) = routes.iter().find(|(_, model)| text(&model["id"]) == self.selected_model) {
                        self.route_inspector(ui, api, providers, provider, model, english, true);
                    }
                },
            );
            }
        });
        if mobile {
            self.mobile_route_detail = next_detail;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn public_model_inspector(
        &mut self,
        ui: &mut egui::Ui,
        api: &mut Api,
        public_name: &str,
        indices: &[usize],
        routes: &[(&Value, &Value)],
        all_relay_accounts: &[projection::RelayAccount],
        relay_stations: &[projection::RelayStation],
        english: bool,
    ) {
        let content_width = (ui.available_width() - 6.).max(200.);
        ui.set_width(content_width);
        ui.set_max_width(content_width);
        ui.spacing_mut().item_spacing = Vec2::ZERO;

        let saved_public_name = indices
            .iter()
            .map(|index| text(&routes[*index].1["model_name"]).trim())
            .find(|name| !name.is_empty())
            .unwrap_or(public_name);
        let domain = &api.snapshot["domains"]["providers_models"];
        let providers = domain["providers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let group = public_group(providers, public_name);
        let complete = group.count == indices.len();
        let custom_context = group.custom;
        let description = public_model_description(providers, public_name);
        self.public_edit
            .sync(public_name, custom_context, &description);

        let model_contexts = &api.snapshot["domains"]["providers_models"]["model_contexts"];
        let context_record = public_context_record(model_contexts, saved_public_name);
        let fallback_context =
            context_record.and_then(|record| public_context_tokens(record, "context_window"));
        let recommended_context = context_record
            .and_then(|record| public_context_tokens(record, "recommended_context_window"))
            .or(fallback_context);
        let context_placeholder = format!(
            "{} {}",
            if english { "Default" } else { "留空默认" },
            public_tokens_text(custom_context.or(fallback_context), english)
        );
        let context_tip = format!(
            "{}\n{}",
            if english {
                format!(
                    "Recommended context: {}",
                    public_tokens_text(recommended_context, english)
                )
            } else {
                format!(
                    "推荐上下文：{}",
                    public_tokens_text(recommended_context, english)
                )
            },
            if english {
                "An unset public context takes the window this app publishes for the model; a GPT route on a relay keeps this app’s default rather than the API entry’s narrower cap. The recommendation is retained alongside it."
            } else {
                "未自定义公开上下文时，该值取本应用为该模型发布的默认窗口；GPT 线路经中转站提供时保留本应用的默认值，而不是该 API 条目的更窄上限。推荐值仍单独保留。"
            }
        );

        let controls_busy = api.busy || api.committing;
        let back_route = routes
            .iter()
            .find(|(_, model)| text(&model["id"]) == self.public_return_model);
        let back_target = back_route.map(|(_, model)| text(&model["id"]).to_owned());
        let back_model_name = back_route
            .map(|(_, model)| {
                let upstream = upstream_model_label(model);
                if upstream.is_empty() {
                    public_name.to_owned()
                } else {
                    upstream
                }
            })
            .unwrap_or_else(|| public_name.to_owned());
        let back_short = if english {
            "Back to model"
        } else {
            "返回模型"
        };
        let back_accessible = if english {
            format!("Back to model {back_model_name}")
        } else {
            format!("返回模型 {back_model_name}")
        };
        let link_width = if back_target.is_some() {
            super::native_navigation_link_width(ui, back_short) + 4.
        } else {
            0.
        };
        let mut back_clicked = false;
        let (header_rect, _) =
            ui.allocate_exact_size(Vec2::new(content_width, 24.), egui::Sense::hover());
        let mut header = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(header_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        header.spacing_mut().item_spacing.x = 0.;
        let title_width = (content_width - link_width - 6.).max(1.);
        header.add_sized(
            [title_width, 24.],
            egui::Label::new(
                RichText::new(public_name)
                    .size(13.)
                    .semibold()
                    .color(ui.tokens().muted_foreground),
            )
            .truncate(),
        );
        if back_target.is_some() {
            header.add_space(6.);
            let link_rect =
                egui::Rect::from_min_size(header.cursor().min, Vec2::new(link_width.max(1.), 24.));
            header.add_space(link_width);
            let response = super::native_navigation_link(
                &mut header,
                link_rect,
                ("public-model-back", back_model_name.as_str()),
                back_short,
                &back_accessible,
                !controls_busy,
            );
            back_clicked = !controls_busy && response.clicked();
        }
        if back_clicked && let Some(target) = back_target {
            self.selected_public.clear();
            if let Some((provider, _)) = back_route {
                self.selected_provider = text(&provider["id"]).to_owned();
            }
            self.selected_model = target.clone();
            self.selected_models.clear();
            self.selected_models.insert(target);
            self.public_return_model.clear();
            self.provider_source_model.clear();
            self.provider_source_routes = false;
        }

        ui.add_space(6.);
        draw_divider(ui, content_width);
        ui.add_space(6.);

        ui.allocate_ui_with_layout(
            Vec2::new(content_width, 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.;
                native_field_label(
                    ui,
                    if english {
                        "Public model"
                    } else {
                        "公开模型"
                    },
                    PUBLIC_FIELD_LABEL_WIDTH,
                    26.,
                );
                ui.add_space(6.);
                let field_width = (content_width - PUBLIC_FIELD_LABEL_WIDTH - 6.).max(20.);
                let salt = format!("public-edit-name:{public_name}");
                let response = crate::settings::native_text_field(
                    ui,
                    &salt,
                    &mut self.public_edit.name,
                    field_width,
                    !controls_busy,
                    "",
                );
                if response.lost_focus() {
                    let next = self.public_edit.name.trim().to_owned();
                    if next.is_empty() {
                        self.public_edit
                            .name
                            .clone_from(&self.public_edit.name_base);
                    } else if next != self.public_edit.name_base {
                        self.public_edit.name_base.clone_from(&next);
                        self.public_edit.pending_public_name.clone_from(&next);
                        self.pending.push(api.dispatch_live(
                            "public.model_patch",
                            json!({
                                "public_model": public_name,
                                "changes": {"name": next},
                            }),
                        ));
                    } else {
                        self.public_edit.name.clone_from(&next);
                    }
                }
            },
        );
        ui.add_space(4.);
        ui.allocate_ui_with_layout(
            Vec2::new(content_width, 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.;
                native_field_label(
                    ui,
                    if english {
                        "Public context"
                    } else {
                        "公开上下文"
                    },
                    PUBLIC_FIELD_LABEL_WIDTH,
                    26.,
                );
                ui.add_space(6.);
                let control_width = (content_width - PUBLIC_FIELD_LABEL_WIDTH - 6.).max(20.);
                let field_width = (control_width - kit::TOOL_SIZE - 6.).max(20.);
                let salt = format!("public-edit-context:{public_name}");
                let response = crate::settings::native_text_field(
                    ui,
                    &salt,
                    &mut self.public_edit.context,
                    field_width,
                    !controls_busy,
                    &context_placeholder,
                );
                if response.lost_focus()
                    && self.public_edit.context.trim() != self.public_edit.context_base
                {
                    let raw = self.public_edit.context.trim().to_owned();
                    let value = if raw.is_empty() || raw == "0" {
                        self.public_edit.context.clear();
                        self.public_edit.context_base.clear();
                        Some(Value::Null)
                    } else if let Ok(value) = raw.parse::<u64>()
                        && value > 0
                    {
                        let normalized = value.to_string();
                        self.public_edit.context.clone_from(&normalized);
                        self.public_edit.context_base.clone_from(&normalized);
                        Some(Value::from(value))
                    } else {
                        self.public_edit
                            .context
                            .clone_from(&self.public_edit.context_base);
                        None
                    };
                    if let Some(value) = value {
                        self.pending.push(api.dispatch_live(
                            "public.model_patch",
                            json!({
                                "public_model": public_name,
                                "changes": {"max_input_tokens": value},
                            }),
                        ));
                    }
                } else if response.lost_focus() {
                    self.public_edit
                        .context
                        .clone_from(&self.public_edit.context_base);
                }
                ui.add_space(6.);
                kit::help_button(ui, &context_tip, english);
            },
        );

        ui.add_space(4.);
        self.public_edit.description.row(
            ui,
            ModelTextKind::Description,
            &description,
            PUBLIC_FIELD_LABEL_WIDTH,
            english,
            !controls_busy,
        );
        self.public_edit.description.show(
            ui.ctx(),
            api,
            ModelTextKind::Description,
            json!(self.public_edit.target),
        );
        ui.add_space(6.);
        draw_divider(ui, content_width);
        ui.add_space(6.);

        let mut probing_rows = Vec::with_capacity(indices.len());
        for index in indices {
            let (provider, model) = routes[*index];
            let key = probe::route_key(text(&provider["id"]), text(&model["id"]));
            let fingerprint = probe::input_fingerprint(provider, model);
            let model_id = text(&model["id"]);
            probing_rows.push(
                self.probe
                    .presentation(&key, &fingerprint, model, english)
                    .probing
                    || self
                        .speed_pending
                        .iter()
                        .any(|(_, pending_id, _)| pending_id == model_id),
            );
        }
        let any_probing = probing_rows.iter().any(|probing| *probing);
        let unavailable = controls_busy || self.speed_active || any_probing || indices.is_empty();
        let progress = self.speed_active && self.speed_public == public_name;
        let heading = if progress {
            format!("{}/{}", self.speed_done, self.speed_total)
        } else {
            format!(
                "{} · {}",
                if english { "Routes" } else { "路由" },
                indices.len()
            )
        };
        let batch_label = if english { "Test all" } else { "批量测速" };
        let batch = kit::Button::secondary(batch_label)
            .icon(&lucide::SCAN_LINE)
            .enabled(!unavailable)
            .busy(progress);
        let batch_width = batch.measured_width(ui);
        let start_batch = ui
            .allocate_ui_with_layout(
                Vec2::new(content_width, kit::BUTTON_HEIGHT),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.;
                    let heading_width = (content_width - batch_width - 6.).max(1.);
                    ui.add_sized(
                        [heading_width, kit::BUTTON_HEIGHT],
                        egui::Label::new(
                            RichText::new(heading)
                                .size(13.)
                                .semibold()
                                .color(ui.tokens().muted_foreground),
                        )
                        .truncate(),
                    );
                    ui.add_space(6.);
                    batch.show(ui).clicked()
                },
            )
            .inner;
        if start_batch {
            self.start_public_speed_batch(api, public_name, indices, routes);
        }

        ui.add_space(6.);
        let list_height = (ui.available_height() - 33.).max(PUBLIC_SPEED_ROW_HEIGHT + 2.);
        let inner_height = (list_height - 2.).max(1.);
        let mut reorder_request = None;
        egui::Frame::NONE
            .fill(ui.tokens().background)
            .stroke(egui::Stroke::new(1_f32, ui.tokens().border))
            .corner_radius(6.)
            .inner_margin(0.)
            .show(ui, |ui| {
                ui.set_width((content_width - 2.).max(1.));
                ui.set_min_height(inner_height);
                ui.set_max_height(inner_height);
                ui.spacing_mut().item_spacing.y = 0.;
                crate::scroll::PersistentVertical::new()
                    .id_salt(("public-speed-list", public_name))
                    .auto_shrink([false, false])
                    .max_height(inner_height)
                    .show_rows(ui, PUBLIC_SPEED_ROW_HEIGHT, indices.len(), |ui, visible| {
                        ui.set_width(ui.available_width());
                        for position in visible {
                            let index = &indices[position];
                            let (provider, model) = routes[*index];
                            let provider_id = text(&provider["id"]);
                            let model_id = text(&model["id"]);
                            let accounts = projection::provider_accounts(
                                provider,
                                all_relay_accounts,
                                relay_stations,
                            );
                            let live = self
                                .speed_results
                                .iter()
                                .find(|(key, _)| key == model_id)
                                .map(|(_, success)| {
                                    if *success {
                                        let (rate, first) = self
                                            .speed_readings
                                            .get(model_id)
                                            .copied()
                                            .unwrap_or((0., 0.));
                                        LiveSpeed::Success { rate, first }
                                    } else {
                                        LiveSpeed::Failed {
                                            first: self
                                                .speed_readings
                                                .get(model_id)
                                                .map(|(_, first)| *first),
                                        }
                                    }
                                });
                            let row = public_route_row(
                                provider,
                                model,
                                public_name,
                                english,
                                &accounts,
                                probing_rows[position],
                                live,
                            );
                            let (row_rect, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width().max(1.), PUBLIC_SPEED_ROW_HEIGHT),
                                egui::Sense::hover(),
                            );
                            let dragging = self.public_edit.drag;
                            let picked = dragging.is_some_and(|drag| drag.from == position);
                            let dropping = dragging
                                .is_some_and(|drag| drag.from != position && drag.to == position);
                            if picked {
                                ui.painter().rect_filled(
                                    row_rect,
                                    0.,
                                    ui.tokens().selected_unfocused(),
                                );
                            }
                            if dropping {
                                let dragging_up = dragging.is_some_and(|drag| drag.from > position);
                                let y = if dragging_up {
                                    row_rect.top() + 1.
                                } else {
                                    row_rect.bottom() - 1.
                                };
                                ui.painter().hline(
                                    row_rect.x_range(),
                                    y,
                                    egui::Stroke::new(2_f32, ui.tokens().primary),
                                );
                            }
                            ui.painter().hline(
                                row_rect.x_range(),
                                row_rect.bottom(),
                                egui::Stroke::new(1_f32, ui.tokens().border),
                            );

                            let grip_rect = egui::Rect::from_min_size(
                                row_rect.min,
                                Vec2::new(26., PUBLIC_SPEED_ROW_HEIGHT),
                            );
                            let draggable = complete && !unavailable && indices.len() > 1;
                            let grip_id = egui::Id::new((
                                "public-speed-grip",
                                public_name,
                                provider_id,
                                model_id,
                            ));
                            let grip = ui.interact(
                                grip_rect,
                                grip_id,
                                if draggable {
                                    egui::Sense::drag()
                                } else {
                                    egui::Sense::hover()
                                },
                            );
                            let drag_label = if english {
                                format!("Drag to reorder {}", row.provider_name)
                            } else {
                                format!("拖动调整 {} 的顺序", row.provider_name)
                            };
                            grip.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Other,
                                    draggable,
                                    drag_label.as_str(),
                                )
                            });
                            if draggable && grip.dragged() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                            } else if draggable && grip.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                            }
                            ui.ctx().accesskit_node_builder(grip.id, |node| {
                                node.set_role_description(if english {
                                    "Reorder handle"
                                } else {
                                    "排序拖柄"
                                });
                            });
                            if grip.has_focus() && !grip.hovered() {
                                kit::focus_ring(ui, grip_rect.shrink(2.), 4.);
                            }
                            shadcn_egui::components::icon::paint_icon(
                                ui.painter(),
                                egui::Rect::from_center_size(grip_rect.center(), Vec2::splat(16.)),
                                &lucide::GRIP_VERTICAL,
                                ui.tokens().muted_foreground,
                                shadcn_egui::Theme::current(ui.ctx()).metrics.icon_stroke,
                            );

                            let label_font = egui::FontId::proportional(13.);
                            let meta_font = egui::FontId::proportional(12.);
                            let numbers_natural = ui
                                .painter()
                                .layout_no_wrap(
                                    row.status.clone(),
                                    label_font.clone(),
                                    ui.tokens().foreground,
                                )
                                .size()
                                .x
                                .max(
                                    ui.painter()
                                        .layout_no_wrap(
                                            row.meta.clone(),
                                            meta_font.clone(),
                                            ui.tokens().muted_foreground,
                                        )
                                        .size()
                                        .x,
                                );
                            let numbers_width = numbers_natural.min(row_rect.width() * 0.46).ceil();
                            let numbers_rect = egui::Rect::from_min_max(
                                egui::pos2(row_rect.right() - 10. - numbers_width, row_rect.top()),
                                egui::pos2(row_rect.right() - 10., row_rect.bottom()),
                            );
                            let identity_rect = egui::Rect::from_min_max(
                                egui::pos2(row_rect.left() + 26., row_rect.top()),
                                egui::pos2(
                                    (numbers_rect.left() - 6.).max(row_rect.left() + 27.),
                                    row_rect.bottom(),
                                ),
                            );
                            paint_truncated_line(
                                ui,
                                egui::Rect::from_min_max(
                                    egui::pos2(identity_rect.left(), row_rect.top() + 4.),
                                    egui::pos2(identity_rect.right(), row_rect.top() + 20.),
                                ),
                                &row.provider_name,
                                label_font.clone(),
                                ui.tokens().foreground,
                            );
                            if !row.detail.is_empty() {
                                let detail = middle_ellipsis(
                                    &row.detail,
                                    identity_rect.width().max(1.),
                                    |candidate| {
                                        ui.painter()
                                            .layout_no_wrap(
                                                candidate.to_owned(),
                                                meta_font.clone(),
                                                ui.tokens().muted_foreground,
                                            )
                                            .size()
                                            .x
                                    },
                                );
                                paint_truncated_line(
                                    ui,
                                    egui::Rect::from_min_max(
                                        egui::pos2(identity_rect.left(), row_rect.top() + 21.),
                                        egui::pos2(identity_rect.right(), row_rect.top() + 37.),
                                    ),
                                    &detail,
                                    meta_font.clone(),
                                    ui.tokens().muted_foreground,
                                );
                            }
                            paint_truncated_line_right(
                                ui,
                                egui::Rect::from_min_max(
                                    egui::pos2(numbers_rect.left(), row_rect.top() + 4.),
                                    egui::pos2(numbers_rect.right(), row_rect.top() + 20.),
                                ),
                                &row.status,
                                label_font,
                                if row.failed {
                                    ui.tokens().destructive
                                } else {
                                    ui.tokens().foreground
                                },
                            );
                            paint_truncated_line_right(
                                ui,
                                egui::Rect::from_min_max(
                                    egui::pos2(numbers_rect.left(), row_rect.top() + 21.),
                                    egui::pos2(numbers_rect.right(), row_rect.top() + 37.),
                                ),
                                &row.meta,
                                meta_font,
                                ui.tokens().muted_foreground,
                            );

                            if draggable && grip.drag_started() {
                                let origin_y = grip
                                    .interact_pointer_pos()
                                    .map_or(row_rect.center().y, |position| position.y);
                                self.public_edit.drag = Some(RouteDrag {
                                    from: position,
                                    to: position,
                                    origin_y,
                                });
                            }
                            if draggable
                                && grip.dragged()
                                && let Some(pointer) = grip.interact_pointer_pos()
                                && let Some(mut drag) = self.public_edit.drag
                            {
                                let offset = ((pointer.y - drag.origin_y) / PUBLIC_SPEED_ROW_HEIGHT)
                                    .round() as isize;
                                drag.to = (drag.from as isize + offset)
                                    .clamp(0, indices.len().saturating_sub(1) as isize)
                                    as usize;
                                self.public_edit.drag = Some(drag);
                            }
                            if draggable
                                && grip.drag_stopped()
                                && let Some(drag) = self.public_edit.drag.take()
                                && drag.from != drag.to
                            {
                                reorder_request = Some((drag.from, drag.to));
                            }
                        }
                    });
            });
        if self.public_edit.drag.is_some() && !ui.input(|input| input.pointer.primary_down()) {
            self.public_edit.drag = None;
        }
        if let Some((from, to)) = reorder_request {
            if let Some((route_ids, moved_id)) = reorder_route_ids(routes, indices, from, to) {
                self.pending.push(api.dispatch_live(
                    "routes.reorder_group",
                    json!({
                        "public_model": public_name,
                        "route_ids": route_ids,
                        "moved_id": moved_id,
                    }),
                ));
            }
        }

        ui.add_space(6.);
        let (hint_rect, _) =
            ui.allocate_exact_size(Vec2::new(content_width, 15.), egui::Sense::hover());
        paint_truncated_line(
            ui,
            hint_rect,
            if !complete {
                if english {
                    "Clear type filters to reorder all routes."
                } else {
                    "清除类型筛选后可调整全部路由的顺序。"
                }
            } else if english {
                "Drag handles to reorder. × Multiplier · # Manual"
            } else {
                "拖动左侧手柄调整顺序。× 跟随倍率，# 手动。"
            },
            egui::FontId::proportional(12.),
            ui.tokens().muted_foreground,
        );
        ui.add_space(12.);
    }

    fn start_public_speed_batch(
        &mut self,
        api: &mut Api,
        public_name: &str,
        indices: &[usize],
        routes: &[(&Value, &Value)],
    ) {
        self.speed_pending.clear();
        self.speed_queue.clear();
        self.speed_results.clear();
        self.speed_readings.clear();
        self.speed_public = public_name.to_owned();
        self.speed_active = true;
        self.speed_failed = false;
        self.speed_done = 0;
        self.speed_total = indices.len();
        for index in indices {
            let (provider, model) = routes[*index];
            self.speed_queue.push((
                text(&provider["id"]).to_owned(),
                text(&model["id"]).to_owned(),
                public_name.to_owned(),
            ));
        }
        while self.speed_pending.len() < 3 && !self.speed_queue.is_empty() {
            let (provider, id, _) = self.speed_queue.remove(0);
            let request = api.ipc(
                "probe",
                json!({
                    "domain": "providers_models",
                    "kind": "speed",
                    "model_id": id,
                    "provider_id": provider,
                }),
            );
            self.speed_pending.push((request, id, 0.));
        }
    }
}

fn delete_public_model_confirm(name: &str, count: usize, english: bool) -> Confirm {
    Confirm::with_details(
        if english {
            format!("Delete public model {name}?")
        } else {
            format!("删除公开模型 {name}?")
        },
        if english {
            format!(
                "Removes all {count} routes for this public model, including hidden and disabled routes. Clients no longer see the model; remote station keys are kept."
            )
        } else {
            format!(
                "将删除所有为该公开模型提供上游的路由（共 {count} 条，含已筛选隐藏和已停用的路由）。客户端将不再看到该模型；远端站点密钥保留。"
            )
        },
        if english {
            "Delete".into()
        } else {
            "删除".into()
        },
        if english {
            "Cancel".into()
        } else {
            "取消".into()
        },
        "public.model_delete",
        json!({"public_model":name}),
    )
}

#[derive(Clone, Copy, Debug)]
enum LiveSpeed {
    Success { rate: f64, first: f64 },
    Failed { first: Option<f64> },
}

#[derive(Clone, Debug)]
struct PublicSpeedText {
    status: String,
    meta: String,
    failed: bool,
}

#[derive(Clone, Debug)]
struct PublicRouteRow {
    provider_name: String,
    detail: String,
    status: String,
    meta: String,
    failed: bool,
}

fn route_speed(speed: &Value) -> Option<f64> {
    let rate = speed["output_token_count_per_second"].as_f64()?;
    let first = speed["first_token_seconds"].as_f64()?;
    (speed["status"] == "ok" && rate.is_finite() && rate > 0. && first.is_finite() && first >= 0.)
        .then_some(rate)
}

fn effective_order_text(model: &Value) -> String {
    let order = model["effective_order"]
        .as_f64()
        .or_else(|| model["order"].as_f64())
        .unwrap_or(0.);
    display_number(order)
}

fn route_order_text(
    model: &Value,
    slots: &[projection::KeySlot],
    provided_rows: &[projection::ProvidedRow],
) -> String {
    if model["order_mode"] == "relay_multiplier"
        && let Some(rate) = model_rate(model, slots, provided_rows, None)
    {
        return display_number(rate);
    }
    effective_order_text(model)
}

fn public_speed_text(
    model: &Value,
    followed_rate: Option<f64>,
    english: bool,
    probing: bool,
    live: Option<LiveSpeed>,
) -> PublicSpeedText {
    let stored = &model["probe"];
    let stored_speed = &stored["speed_test"];
    let stored_status = stored_speed["status"].as_str().unwrap_or_default();
    let (rate, first, failed) = if probing {
        (None, None, false)
    } else {
        match live {
            Some(LiveSpeed::Success { rate, first }) => (Some(rate), Some(first), false),
            Some(LiveSpeed::Failed { first }) => (None, first, true),
            None => (
                route_speed(stored_speed),
                stored_speed["first_token_seconds"]
                    .as_f64()
                    .filter(|first| first.is_finite() && *first >= 0.),
                !stored_status.is_empty() || stored["ok"] == false,
            ),
        }
    };
    let status = if probing {
        "…".to_owned()
    } else if let Some(rate) = rate {
        format!("{rate:.1} tok/s")
    } else if failed {
        if english {
            "Speed unavailable"
        } else {
            "测速不可用"
        }
        .to_owned()
    } else {
        "—".to_owned()
    };
    let mut meta = followed_rate.map_or_else(
        || format!("#{}", effective_order_text(model)),
        |rate| format!("×{}", display_number(rate)),
    );
    if let Some(first) = first {
        let ttft = (first * 1000.).round() as i64;
        meta.push_str(&format!(
            " · {}",
            if english {
                format!("First output {ttft} ms")
            } else {
                format!("首输出 {ttft} ms")
            }
        ));
    }
    PublicSpeedText {
        status,
        meta,
        failed: rate.is_none() && failed,
    }
}

fn public_route_detail(upstream: &str, credential: &str, public_name: &str) -> String {
    let mut parts = Vec::new();
    if !upstream.trim().is_empty() && upstream.trim() != public_name.trim() {
        parts.push(upstream.trim());
    }
    if !credential.trim().is_empty() {
        parts.push(credential.trim());
    }
    parts.join(" · ")
}

fn display_upstream_model(value: &str) -> &str {
    let value = value.trim();
    let Some((prefix, rest)) = value.split_once('/') else {
        return value;
    };
    if prefix.eq_ignore_ascii_case("openai")
        || prefix.eq_ignore_ascii_case("anthropic")
        || prefix.eq_ignore_ascii_case("chatgpt")
    {
        rest.trim()
    } else {
        value
    }
}

fn upstream_model_label(model: &Value) -> String {
    let raw = text(&model["upstream_model"]);
    let raw = if raw.is_empty() {
        text(&model["litellm_model"])
    } else {
        raw
    };
    display_upstream_model(raw).to_owned()
}

fn reorder_route_ids(
    routes: &[(&Value, &Value)],
    indices: &[usize],
    from: usize,
    to: usize,
) -> Option<(Vec<String>, String)> {
    if from == to {
        return None;
    }
    let moved = *indices.get(from)?;
    indices.get(to)?;
    let mut ordered = indices.to_vec();
    ordered.remove(from);
    ordered.insert(to, moved);
    let moved_id = text(&routes[moved].1["id"]).to_owned();
    let route_ids = ordered
        .into_iter()
        .map(|index| text(&routes[index].1["id"]).to_owned())
        .collect();
    Some((route_ids, moved_id))
}

#[allow(clippy::too_many_arguments)]
fn public_route_row(
    provider: &Value,
    model: &Value,
    public_name: &str,
    english: bool,
    accounts: &[projection::RelayAccount],
    probing: bool,
    live: Option<LiveSpeed>,
) -> PublicRouteRow {
    let provider_name = {
        let display = text(&provider["display_name"]).trim();
        if !display.is_empty() {
            display.to_owned()
        } else {
            let name = text(&provider["name"]).trim();
            if !name.is_empty() {
                name.to_owned()
            } else if english {
                "New provider".to_owned()
            } else {
                "新建供应商".to_owned()
            }
        }
    };
    let provided = projection::provided_rows(provider, accounts, english);
    let slots = projection::key_slots(provider);
    let credential = projection::model_key_label(model, &slots, &provided, accounts, english);
    let detail = public_route_detail(&upstream_model_label(model), &credential, public_name);
    let followed_rate = if model["order_mode"] == "relay_multiplier" {
        model_rate(model, &slots, &provided, None)
    } else {
        None
    };
    let speed = public_speed_text(model, followed_rate, english, probing, live);
    PublicRouteRow {
        provider_name,
        detail,
        status: speed.status,
        meta: speed.meta,
        failed: speed.failed,
    }
}

fn group_digits(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn public_tokens_text(value: Option<u64>, english: bool) -> String {
    match value {
        Some(0) => if english {
            "Not available"
        } else {
            "不可用"
        }
        .to_owned(),
        Some(value) => group_digits(value),
        None => if english { "None" } else { "无" }.to_owned(),
    }
}

fn public_context_record<'a>(contexts: &'a Value, public_name: &str) -> Option<&'a Value> {
    if let Some(record) = contexts.get(public_name)
        && record.is_object()
    {
        return Some(record);
    }
    let trimmed = public_name.trim();
    if trimmed != public_name
        && let Some(record) = contexts.get(trimmed)
        && record.is_object()
    {
        return Some(record);
    }
    None
}

fn public_context_tokens(record: &Value, key: &str) -> Option<u64> {
    let value = &record[key];
    if let Some(tokens) = value.as_u64() {
        return Some(tokens);
    }
    if let Some(tokens) = value
        .as_str()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|tokens| tokens.is_finite() && *tokens >= 0.)
    {
        return Some(tokens.round() as u64);
    }
    value
        .as_f64()
        .filter(|tokens| tokens.is_finite() && *tokens >= 0.)
        .map(|tokens| tokens.round() as u64)
}

fn middle_ellipsis(text: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> String {
    if max_width <= 0. || text.is_empty() {
        return String::new();
    }
    if measure(text) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 1 {
        return "…".to_owned();
    }
    let candidate = |keep: usize| -> String {
        let prefix = (keep + 1) / 2;
        let suffix = keep / 2;
        let start: String = chars.iter().take(prefix).collect();
        let end: String = chars.iter().skip(chars.len() - suffix).collect();
        format!("{start}…{end}")
    };
    let mut low = 0usize;
    let mut high = chars.len() - 1;
    while low < high {
        let mid = (low + high + 1) / 2;
        if measure(&candidate(mid)) <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    candidate(low)
}

fn paint_truncated_line(
    ui: &egui::Ui,
    rect: egui::Rect,
    label: &str,
    font: egui::FontId,
    color: Color32,
) {
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.));
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.),
        galley,
        color,
    );
}

fn paint_truncated_line_right(
    ui: &egui::Ui,
    rect: egui::Rect,
    label: &str,
    font: egui::FontId,
    color: Color32,
) {
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.));
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(
            rect.right() - galley.size().x,
            rect.center().y - galley.size().y / 2.,
        ),
        galley,
        color,
    );
}

fn draw_divider(ui: &mut egui::Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.), egui::Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        egui::Stroke::new(1_f32, ui.tokens().border),
    );
}

fn delete_route_confirm(provider: &Value, model: &Value, english: bool) -> Confirm {
    let upstream = {
        let value = text(&model["upstream_model"]).trim();
        if value.is_empty() {
            if english {
                "Not available"
            } else {
                "不可用"
            }
        } else {
            value
        }
    };
    let model_name = {
        let value = text(&model["model_name"]).trim();
        if value.is_empty() {
            if english {
                "Unnamed model"
            } else {
                "未命名模型"
            }
        } else {
            value
        }
    };
    Confirm::with_details(
        if english {
            "Delete route?".into()
        } else {
            "删除路由?".into()
        },
        if english {
            format!(
                "{upstream} on {} will be removed from {model_name}.",
                text(&provider["display_name"])
            )
        } else {
            format!(
                "{} 上的 {upstream} 将从“{model_name}”的分组中移除。",
                text(&provider["display_name"])
            )
        },
        if english {
            "Delete".into()
        } else {
            "删除".into()
        },
        if english {
            "Cancel".into()
        } else {
            "取消".into()
        },
        "model.delete",
        json!({
            "provider_id":text(&provider["id"]),
            "model_id":text(&model["id"]),
        }),
    )
}

enum RouteDelete<'a> {
    PublicModel(&'a str),
    Route {
        provider: &'a Value,
        model: &'a Value,
    },
}

impl<'a> RouteDelete<'a> {
    fn active(
        public: &'a str,
        index: Option<usize>,
        routes: &[(&'a Value, &'a Value)],
    ) -> Option<Self> {
        if !public.is_empty() {
            return Some(Self::PublicModel(public));
        }
        let &(provider, model) = routes.get(index?)?;
        Some(Self::Route { provider, model })
    }

    fn label(&self, english: bool) -> &'static str {
        match (self, english) {
            (Self::PublicModel(_), true) => "Delete the active public model and all its routes",
            (Self::PublicModel(_), false) => "删除当前公开模型及其全部路由",
            (Self::Route { .. }, true) => "Delete the active route",
            (Self::Route { .. }, false) => "删除当前路由",
        }
    }

    fn confirm(self, providers: &[Value], english: bool) -> Confirm {
        match self {
            Self::PublicModel(name) => {
                delete_public_model_confirm(name, public_group(providers, name).count, english)
            }
            Self::Route { provider, model } => delete_route_confirm(provider, model, english),
        }
    }
}

fn display_number(value: f64) -> String {
    if value.fract() == 0. {
        format!("{value:.0}")
    } else {
        let mut text = value.to_string();
        if text.contains('.') {
            while text.ends_with('0') {
                text.pop();
            }
        }
        text
    }
}

pub(super) fn protocol_label(surface: &str, _english: bool) -> &'static str {
    match surface {
        "openai/responses" => "OpenAI Responses",
        "openai/chat" => "OpenAI Chat Completions",
        "anthropic" => "Anthropic Messages",
        "openai/images" => "OpenAI Images",
        "openai/videos" => "OpenAI Videos",
        _ => "OpenAI Chat Completions",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_tool_matches_active_row_even_with_a_range_selected() {
        let providers = [json!({"id":"p","display_name":"Station","models":[
            {"id":"one","model_name":"Alpha","upstream_model":"A1"},
            {"id":"two","model_name":"Alpha","upstream_model":"A2","enabled":false},
            {"id":"three","model_name":"alpha","upstream_model":"A3"}
        ]})];
        let p = &providers[0];
        let routes = [(p, &p["models"][0]), (p, &p["models"][1])];
        let groups = [(String::from("Alpha"), vec![0, 1])];
        let keys = route_table_row_keys(&groups, &routes);
        let mut panel = Providers::default();
        panel.route_rows.sync(&keys[0]);
        let active = panel.route_rows.click(&keys, "two", egui::Modifiers::SHIFT);
        panel.select_route_table_key(&active, &routes, &groups);
        assert_eq!(panel.route_rows.selected.len(), 3);
        let index = routes
            .iter()
            .position(|(_, model)| model["id"] == panel.selected_model);
        let target = RouteDelete::active(&panel.selected_public, index, &routes).unwrap();
        assert_eq!(target.label(true), "Delete the active route");
        assert_eq!(target.label(false), "删除当前路由");
        let confirm = target.confirm(&providers, true);
        assert_eq!(
            confirm.action_payload(),
            ("model.delete", &json!({"model_id":"two","provider_id":"p"}))
        );
        assert!(confirm.copy().1.contains("A2"));

        panel.select_route_table_key(&keys[0], &routes, &groups);
        let target = RouteDelete::active(&panel.selected_public, None, &routes).unwrap();
        assert!(target.label(true).contains("all its routes"));
        assert!(target.label(false).contains("全部路由"));
        let confirm = target.confirm(&providers, true);
        assert_eq!(
            confirm.action_payload(),
            ("public.model_delete", &json!({"public_model":"Alpha"}))
        );
        assert!(confirm.copy().1.contains("all 2 routes"));
        assert!(RouteDelete::active("", None, &routes).is_none());
    }

    #[test]
    fn note_footer_keeps_actions_in_place_while_saving() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        ctx.enable_accesskit();
        for english in [false, true] {
            let mut positions = None;
            for saving in [false, true] {
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(296., 80.),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        assert_eq!(model_text_footer(ui, english, saving, true), (false, false));
                        assert!(ui.min_rect().right() <= 297.);
                    },
                );
                let tree = output.platform_output.accesskit_update.unwrap();
                let labels = if english {
                    ["Save and Close", "Close"]
                } else {
                    ["保存并关闭", "关闭"]
                };
                let bounds = labels.map(|label| {
                    let (_, node) = tree
                        .nodes
                        .iter()
                        .find(|(_, node)| node.label() == Some(label))
                        .unwrap();
                    assert_eq!(node.is_disabled(), saving);
                    assert_eq!(node.is_busy(), saving && label == labels[0]);
                    let rect = node.bounds().unwrap();
                    assert_eq!(rect.y1 - rect.y0, f64::from(kit::BUTTON_HEIGHT));
                    rect
                });
                assert!(bounds[1].x1 < bounds[0].x0);
                assert_eq!(*positions.get_or_insert(bounds), bounds);
            }
        }
    }

    #[test]
    fn protocol_labels_match_original_menu_titles() {
        assert_eq!(protocol_label("openai/responses", true), "OpenAI Responses");
        assert_eq!(
            protocol_label("openai/chat", false),
            "OpenAI Chat Completions"
        );
        assert_eq!(protocol_label("anthropic", true), "Anthropic Messages");
        assert_eq!(protocol_label("openai/images", false), "OpenAI Images");
        assert_eq!(protocol_label("openai/videos", true), "OpenAI Videos");
    }

    #[test]
    fn route_placeholder_uses_original_case_folded_numeric_suffix() {
        assert_eq!(unique_route_model_name(&[], "New model"), "New model");
        assert_eq!(
            unique_route_model_name(&["new MODEL".into()], "New model"),
            "New model2"
        );
        assert_eq!(
            unique_route_model_name(
                &["新建模型".into(), "新建模型2".into(), " 新建模型3 ".into()],
                "新建模型"
            ),
            "新建模型4"
        );
    }

    #[test]
    fn route_key_inheritance_matches_slot_then_unambiguous_name() {
        let provider = json!({
            "key_states": [
                {"id": "slot-a", "name": "alpha"},
                {"id": "slot-b", "name": "duplicate"},
                {"id": "slot-c", "name": "duplicate"},
                {"id": "slot-d", "api_key_name": "fallback"}
            ]
        });
        assert_eq!(
            route_model_key_state(
                &json!({"provider_key_id":"slot-b","api_key_name":"alpha"}),
                &provider
            ),
            Some(("slot-b".into(), "duplicate".into()))
        );
        assert_eq!(
            route_model_key_state(&json!({"api_key_name":"alpha"}), &provider),
            Some(("slot-a".into(), "alpha".into()))
        );
        assert_eq!(
            route_model_key_state(&json!({"api_key_name":"duplicate"}), &provider),
            None
        );
        let states = provider["key_states"].as_array().unwrap();
        assert_eq!(
            selected_route_key_state(states, "custom:slot-b"),
            Some(("slot-b".into(), "duplicate".into()))
        );
        assert_eq!(
            route_provider_key_state(&provider["key_states"][3]),
            Some(("slot-d".into(), "fallback".into()))
        );
    }

    #[test]
    fn added_route_id_reads_core_reply_shapes_and_ignores_empty_ids() {
        assert_eq!(
            added_route_id(&json!({"action_summary":{"added_rows":[{"id":"route-1"}]}})),
            Some("route-1".into())
        );
        assert_eq!(
            added_route_id(&json!({"result":{"action_summary":{"added_rows":[{"id":"route-2"}]}}})),
            Some("route-2".into())
        );
        assert_eq!(
            added_route_id(&json!({"action_summary":{"added_rows":[{"id":""}]}})),
            None
        );
    }

    #[test]
    fn route_speed_matches_latest_original_and_rejects_buffered_bursts() {
        assert_eq!(
            route_speed(&json!({
                "status": "ok",
                "output_token_count_per_second": 12.5,
                "first_token_seconds": 0.25
            })),
            Some(12.5)
        );
        assert_eq!(
            route_speed(&json!({
                "status": "ok",
                "first_token_seconds": 0.25,
                "seconds": 0.0
            })),
            None
        );
        assert_eq!(
            route_speed(&json!({
                "status": "error",
                "output_token_count_per_second": 12.5,
                "first_token_seconds": 0.25
            })),
            None
        );
        assert_eq!(
            route_speed(&json!({
                "status": "ok",
                "output_token_count_per_second": 12.5,
                "first_token_seconds": -0.1
            })),
            None
        );
    }

    #[test]
    fn mobile_route_tap_opens_details_and_returns_to_the_same_route() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        crate::mobile::set_web(&ctx, true);
        ctx.enable_accesskit();
        let providers = [
            json!({"id":"p","display_name":"Fixture station","enabled":true,"models":[
                {"id":"one","model_name":"Flash","upstream_model":"Upstream A","order":1},
                {"id":"two","model_name":"Flash","upstream_model":"Upstream B","order":2}
            ]}),
        ];
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"revision":1,"language":"en",
            "domains":{"providers_models":{"providers":providers}}})
        .into();
        let mut panel = Providers::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(320., 340.));
        let mut frame = |panel: &mut Providers, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| panel.routes_workspace(ui, &mut api, &providers),
            )
        };
        let bounds = |output: &egui::FullOutput, label: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, node)| node.label().is_some_and(|l| l.starts_with(label)))
                .and_then(|(_, node)| node.bounds())
        };
        let tap = |output: &egui::FullOutput, label: &str| {
            let rect = bounds(output, label).expect(label);
            assert!(rect.y1 - rect.y0 >= f64::from(crate::mobile::TARGET) - 1.);
            assert!(rect.x0 >= 0. && rect.x1 <= 321. && rect.y0 >= 0. && rect.y1 <= 340.);
            let pos = egui::pos2(
                ((rect.x0 + rect.x1) / 2.) as f32,
                ((rect.y0 + rect.y1) / 2.) as f32,
            );
            let mut events = vec![egui::Event::PointerMoved(pos)];
            events.extend([true, false].map(|pressed| egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            }));
            events
        };
        let _ = frame(&mut panel, vec![]);
        let list = frame(&mut panel, vec![]);
        let route = "Upstream B, Fixture station,";
        let _ = frame(&mut panel, tap(&list, route));
        assert!(panel.mobile_route_detail);
        assert_eq!(panel.selected_model, "two");
        let detail = frame(&mut panel, vec![]);
        assert!(bounds(&detail, route).is_none());
        let _ = frame(&mut panel, tap(&detail, "Routes"));
        assert!(!panel.mobile_route_detail);
        assert_eq!(panel.selected_model, "two");
        let list = frame(&mut panel, vec![]);
        assert!(bounds(&list, route).is_some());
    }

    #[test]
    fn route_table_shows_distinct_negative_orders_without_truncation() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let providers = [json!({"id":"p","display_name":"Station","models":[
            {"id":"one","model_name":"Flash","upstream_model":"A","order":-5555},
            {"id":"two","model_name":"Flash","upstream_model":"B","order":-5556},
            {"id":"three","model_name":"Flash","upstream_model":"C","order":-1234.56}
        ]})];
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        for language in ["zh-Hans", "en"] {
            api.snapshot = json!({
                "language":language,"domains":{"providers_models":{"providers":providers}}
            })
            .into();
            let mut panel = Providers::default();
            for width in [780., 1500.] {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 600.),
                    )),
                    ..Default::default()
                };
                let output =
                    ctx.run_ui(input, |ui| panel.routes_workspace(ui, &mut api, &providers));
                let orders = output
                    .shapes
                    .iter()
                    .filter_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text().starts_with('-') => {
                            Some((text.galley.text(), text.galley.elided))
                        }
                        _ => None,
                    })
                    .take(3)
                    .collect::<Vec<_>>();
                assert_eq!(
                    orders,
                    [("-5556", false), ("-5555", false), ("-1234.56", false)],
                    "{language} {width}"
                );
            }
        }
    }

    #[test]
    fn route_table_order_uses_the_bound_multiplier_when_following_it() {
        let slots = [projection::KeySlot {
            id: "slot-image".into(),
            source_kind: "relay".into(),
            account_id: "account".into(),
            resource_id: "resource".into(),
            ..Default::default()
        }];
        let rows = [projection::ProvidedRow {
            account_id: "account".into(),
            resource_id: "resource".into(),
            multiplier: Some(0.05),
            ..Default::default()
        }];
        let following = json!({
            "order": 0,
            "effective_order": 0,
            "order_mode": "relay_multiplier",
            "provider_key_id": "slot-image"
        });
        assert_eq!(route_order_text(&following, &slots, &rows), "0.05");
        let manual = json!({"order": 0.2, "order_mode": "manual"});
        assert_eq!(route_order_text(&manual, &slots, &rows), "0.2");
    }

    #[test]
    fn public_speed_text_matches_success_failure_probe_and_burst_copy() {
        let success = json!({
            "order_mode": "relay_multiplier",
            "order": 2.4,
            "probe": {
                "ok": true,
                "speed_test": {
                    "status": "ok",
                    "output_token_count_per_second": 42.34,
                    "first_token_seconds": 0.456
                }
            }
        });
        let zh = public_speed_text(&success, Some(2.4), false, false, None);
        assert_eq!(zh.status, "42.3 tok/s");
        assert_eq!(zh.meta, "×2.4 · 首输出 456 ms");
        assert!(!zh.failed);
        let en = public_speed_text(&success, Some(2.4), true, false, None);
        assert_eq!(en.meta, "×2.4 · First output 456 ms");
        assert_eq!(
            public_speed_text(&success, None, true, true, None).meta,
            "#2.4"
        );

        let burst = json!({
            "order_mode": "manual",
            "order": 1,
            "probe": {
                "ok": true,
                "speed_test": {
                    "status": "ok",
                    "first_token_seconds": 0.25
                }
            }
        });
        let unavailable = public_speed_text(&burst, None, true, false, None);
        assert_eq!(unavailable.status, "Speed unavailable");
        assert_eq!(unavailable.meta, "#1 · First output 250 ms");
        assert!(unavailable.failed);

        let probing = public_speed_text(&success, Some(2.4), false, true, None);
        assert_eq!(probing.status, "…");
        assert_eq!(probing.meta, "×2.4");
        assert!(!probing.failed);

        let live_failure = public_speed_text(
            &success,
            Some(2.4),
            false,
            false,
            Some(LiveSpeed::Failed { first: None }),
        );
        assert_eq!(live_failure.status, "测速不可用");
        assert_eq!(live_failure.meta, "×2.4");
        assert!(live_failure.failed);
        let live_partial = public_speed_text(
            &success,
            Some(2.4),
            false,
            false,
            Some(LiveSpeed::Failed { first: Some(0.75) }),
        );
        assert_eq!(live_partial.meta, "×2.4 · 首输出 750 ms");
        let live_success = public_speed_text(
            &burst,
            None,
            false,
            false,
            Some(LiveSpeed::Success {
                rate: 19.34,
                first: 0.5,
            }),
        );
        assert_eq!(live_success.status, "19.3 tok/s");
        assert_eq!(live_success.meta, "#1 · 首输出 500 ms");
        assert!(!live_success.failed);
    }

    #[test]
    fn public_context_tokens_and_labels_match_original_formatting() {
        assert_eq!(public_tokens_text(Some(1_000_000), true), "1,000,000");
        assert_eq!(public_tokens_text(Some(0), true), "Not available");
        assert_eq!(public_tokens_text(Some(0), false), "不可用");
        assert_eq!(public_tokens_text(None, true), "None");
        assert_eq!(public_tokens_text(None, false), "无");

        let contexts = json!({
            "gpt-5": {"context_window": 1_050_000, "recommended_context_window": 400_000.0},
            "video": {"context_window": 0}
        });
        let record = public_context_record(&contexts, " gpt-5 ").unwrap();
        assert_eq!(
            public_context_tokens(record, "context_window"),
            Some(1_050_000)
        );
        assert_eq!(
            public_context_tokens(record, "recommended_context_window"),
            Some(400_000)
        );
        assert_eq!(
            public_context_tokens(
                public_context_record(&contexts, "video").unwrap(),
                "context_window"
            ),
            Some(0)
        );
        assert!(public_context_record(&contexts, "missing").is_none());
        assert_eq!(
            public_context_tokens(&json!({"context_window": -1}), "context_window"),
            None
        );
    }

    #[test]
    fn route_detail_uses_display_upstream_and_joins_credential() {
        assert_eq!(
            public_route_detail("openai/gpt-5", "Team key", "gpt-5"),
            "openai/gpt-5 · Team key"
        );
        assert_eq!(
            public_route_detail("gpt-5", "Team key", "gpt-5"),
            "Team key"
        );
        assert_eq!(
            public_route_detail("vendor/model", "", "alias"),
            "vendor/model"
        );
        assert_eq!(display_upstream_model(" openai/gpt-5 "), "gpt-5");
        assert_eq!(display_upstream_model("anthropic/claude-5"), "claude-5");
        assert_eq!(display_upstream_model("vendor/model"), "vendor/model");
        assert_eq!(
            upstream_model_label(&json!({"litellm_model":"chatgpt/gpt-5"})),
            "gpt-5"
        );
    }

    #[test]
    fn middle_ellipsis_keeps_both_ends_within_width() {
        let measure = |value: &str| value.chars().count() as f32;
        assert_eq!(middle_ellipsis("abcdefghij", 10., measure), "abcdefghij");
        assert_eq!(middle_ellipsis("abcdefghij", 7., measure), "abc…hij");
        assert_eq!(middle_ellipsis("abcdefghij", 2., measure), "a…");
        assert_eq!(
            middle_ellipsis("甲乙丙丁戊己庚辛", 5., measure),
            "甲乙…庚辛"
        );
        assert_eq!(middle_ellipsis("abc", 0., measure), "");
    }

    #[test]
    fn route_reorder_moves_one_id_and_preserves_other_rows() {
        let rows = [
            (json!({}), json!({"id":"a"})),
            (json!({}), json!({"id":"b"})),
            (json!({}), json!({"id":"c"})),
            (json!({}), json!({"id":"d"})),
        ];
        let routes = rows.each_ref().map(|(provider, model)| (provider, model));
        assert_eq!(
            reorder_route_ids(&routes, &[0, 1, 2, 3], 3, 1),
            Some((
                vec!["a".into(), "d".into(), "b".into(), "c".into()],
                "d".into()
            ))
        );
        assert_eq!(
            reorder_route_ids(&routes, &[0, 1, 2, 3], 0, 3),
            Some((
                vec!["b".into(), "c".into(), "d".into(), "a".into()],
                "a".into()
            ))
        );
        assert!(reorder_route_ids(&routes, &[0, 1, 2, 3], 1, 1).is_none());
        assert!(reorder_route_ids(&routes, &[0, 1], 0, 2).is_none());
    }

    #[test]
    fn public_edit_state_preserves_dirty_drafts_and_clears_rename_on_target_change() {
        let mut state = PublicEditState::default();
        state.sync("Alpha", Some(128_000), "Original description");
        assert_eq!(state.name, "Alpha");
        assert_eq!(state.context, "128000");
        assert_eq!(state.description.value, "Original description");

        state.name = "Beta".into();
        state.context = "64000".into();
        state.description.open = true;
        state.description.value = "Draft description".into();
        state.sync("Alpha", Some(128_000), "Updated description");
        assert_eq!(state.name, "Beta");
        assert_eq!(state.context, "64000");
        assert_eq!(state.description.value, "Draft description");

        state.pending_public_name = "Beta".into();
        state.drag = Some(RouteDrag {
            from: 0,
            to: 1,
            origin_y: 20.,
        });
        state.sync("Beta", None, "Other model");
        assert_eq!(state.name, "Beta");
        assert_eq!(state.name_base, "Beta");
        assert!(state.context.is_empty());
        assert!(state.pending_public_name.is_empty());
        assert!(state.drag.is_none());
        assert_eq!(state.description.value, "Other model");
        assert!(!state.description.open);
        state.sync("Beta", None, "Refreshed description");
        assert_eq!(state.description.value, "Refreshed description");
    }

    #[test]
    fn public_context_and_delete_impact_ignore_type_filters_but_not_case() {
        let providers = [json!({"models":[
            {"model_name":"Alpha", "max_input_tokens":64000},
            {"model_name":"Alpha", "serves_images":true, "max_input_tokens":"32000"},
            {"model_name":"alpha", "max_input_tokens":100}
        ]})];
        let contexts =
            json!({"Alpha":{"context_window":128000,"recommended_context_window":96000}});
        assert_eq!(public_group(&providers, "Alpha").count, 2);
        assert_eq!(
            context_labels(&providers, &contexts, "Alpha", true),
            ("32,000".into(), "96,000".into())
        );
        assert_eq!(
            context_labels(&providers, &contexts, "alpha", true),
            ("100".into(), "None".into())
        );
    }

    #[test]
    fn public_model_descriptions_combine_distinct_routes_including_disabled_ones() {
        let providers = [
            json!({"models":[
                {"model_name":"Alpha","description":"First"},
                {"model_name":"Alpha","description":"First"},
                {"model_name":"alpha","description":"Different case"}
            ]}),
            json!({"enabled":false,"models":[
                {"model_name":"Alpha","description":"Second","enabled":false},
                {"model_name":"Alpha","description":""}
            ]}),
        ];
        assert_eq!(
            public_model_description(&providers, "Alpha"),
            "First\nSecond"
        );
        assert_eq!(
            public_model_description(&providers, "alpha"),
            "Different case"
        );
        assert_eq!(public_model_description(&providers, "Missing"), "");
    }

    #[test]
    fn route_settings_preview_the_public_description_below_the_private_remark() {
        for width in [320., 500.] {
            let ctx = egui::Context::default();
            crate::install_style(&ctx);
            let provider = json!({"id":"demo","display_name":"Demo","models":[{
                "id":"route-1","model_name":"Alpha","upstream_model":"alpha-upstream","description":"Shared description","remark":"Private remark"
            }]});
            let model = &provider["models"][0];
            let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
            api.snapshot = json!({"revision":0,"domains":{"providers_models":{"providers":[provider.clone()]}}}).into();
            let mut providers = Providers::default();
            let input = || egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(width, 800.),
                )),
                ..Default::default()
            };
            let texts = |output: egui::FullOutput| {
                output
                    .shapes
                    .into_iter()
                    .filter_map(|shape| match shape.shape {
                        egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let public = texts(ctx.run_ui(input(), |ui| {
                providers.public_model_inspector(
                    ui,
                    &mut api,
                    "Alpha",
                    &[0],
                    &[(&provider, model)],
                    &[],
                    &[],
                    true,
                );
            }));
            assert!(
                public.iter().any(|text| text == "Description"),
                "{public:?}"
            );
            assert!(
                public.iter().any(|text| text == "Shared description"),
                "{public:?}"
            );
            assert!(
                !public.iter().any(|text| text == "Private remark"),
                "{public:?}"
            );
            let route = texts(ctx.run_ui(input(), |ui| {
                providers.route_inspector(
                    ui,
                    &mut api,
                    std::slice::from_ref(&provider),
                    &provider,
                    model,
                    true,
                    true,
                );
            }));
            assert!(route.iter().any(|text| text == "Remark"), "{route:?}");
            let position = |label| route.iter().position(|text| text == label).unwrap();
            assert!(position("Private remark") < position("Public desc."));
            assert!(position("Public desc.") < position("Shared description"));
            assert!(route.iter().any(|text| text == "Settings"), "{route:?}");
        }
    }

    #[test]
    fn public_description_button_opens_the_matching_public_model_for_audio() {
        let ctx = egui::Context::default();
        crate::install_style(&ctx);
        let providers = [json!({"id":"demo","display_name":"Demo","models":[
            {"id":"voice","model_name":"Alpha","upstream_model":"voice-v2","model_info_extra":{"mode":"audio_generation"}},
            {"id":"other","model_name":"alpha","description":"Different case"},
            {"id":"shared","model_name":"Alpha","description":"Shared"}
        ]})];
        let mut api = Api::new(ctx.clone(), "http://127.0.0.1:9".into(), None, None);
        api.snapshot = json!({"domains":{"providers_models":{"providers":providers}}}).into();
        let mut panel = Providers::default();
        panel.selected_model = "voice".into();
        panel.selected_models.insert("voice".into());
        panel.route_search = super::super::filter::ModelFilter::new("unrelated -type:image");
        let frame = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(800., 700.),
            )),
            events,
            ..Default::default()
        };
        let mut inspector = |ui: &mut egui::Ui| {
            panel.route_inspector(
                ui,
                &mut api,
                &providers,
                &providers[0],
                &providers[0]["models"][0],
                false,
                false,
            );
        };
        let output = ctx.run_ui(frame(vec![]), &mut inspector);
        let center = |label| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.size() / 2.)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        let pos = center("去设置");
        assert!(center("备注").y < center("公开描述").y);
        assert!(center("Shared").x < pos.x);
        let mut events = vec![egui::Event::PointerMoved(pos)];
        events.extend([true, false].map(|pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }));
        let _ = ctx.run_ui(frame(events), inspector);
        assert!(panel.take_open_routes());
        let _ = ctx.run_ui(frame(vec![]), |ui| {
            panel.routes_workspace(ui, &mut api, &providers);
        });
        assert_eq!(panel.selected_public, "Alpha");
        assert_eq!(panel.public_edit.description.value, "Shared");
        assert_eq!(panel.public_return_model, "voice");
        assert_eq!(panel.route_search.text, "-type:image");
        assert!(panel.selected_model.is_empty());
        assert!(panel.selected_models.is_empty());
        assert!(!panel.public_edit.description.open);
    }
}
