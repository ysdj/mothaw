use serde_json::{Value, json};
use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct LiveView {
    edits: Vec<Edit>,
    cached: Option<(Weak<Value>, Arc<Value>)>,
}

struct Edit {
    id: u64,
    kind: String,
    payload: Value,
    revision: Option<u64>,
}

impl LiveView {
    pub(super) fn service(&mut self, id: u64, field: &str, value: Value) {
        self.edits.push(Edit {
            id,
            kind: "service.preference".into(),
            payload: json!({"field":field,"value":value}),
            revision: None,
        });
        self.cached = None;
    }

    pub(super) fn push(&mut self, id: u64, domain: &str, kind: &str, payload: &Value) {
        if domain == "runtime"
            || domain == "providers_models"
                && matches!(
                    kind,
                    "model.patch"
                        | "provider.patch"
                        | "service_provider.patch"
                        | "routes.reorder_group"
                        | "public.model_patch"
                        | "model.delete"
                        | "model.delete_many"
                        | "public.model_delete"
                        | "provider.delete"
                        | "service_provider.delete"
                        | "model.select_relay_resource"
                        | "model.move_provider"
                        | "provider.relay_station_update"
                )
        {
            self.edits.push(Edit {
                id,
                kind: kind.into(),
                payload: payload.clone(),
                revision: None,
            });
            self.cached = None;
        }
    }

    pub(super) fn finish(&mut self, id: u64, revision: Option<u64>) {
        if let Some(index) = self.edits.iter().position(|edit| edit.id == id) {
            if let Some(revision) = revision {
                self.edits[index].revision = Some(revision);
            } else {
                self.edits.remove(index);
            }
            self.cached = None;
        }
    }

    pub(super) fn clear(&mut self) {
        self.edits.clear();
        self.cached = None;
    }

    pub(super) fn snapshot(&mut self, base: &Arc<Value>) -> Arc<Value> {
        let projected = super::projection_revision(base);
        self.edits
            .retain(|edit| edit.revision.is_none() || projected < edit.revision);
        if self.edits.is_empty() {
            self.cached = None;
            return base.clone();
        }
        let source = Arc::downgrade(base);
        if let Some((cached_source, value)) = &self.cached
            && source.ptr_eq(cached_source)
        {
            return value.clone();
        }
        let mut value = (**base).clone();
        for edit in &self.edits {
            if edit.kind == "service.preference" {
                let field = edit.payload["field"].as_str().expect("service field");
                value["service"][field] = edit.payload["value"].clone();
            } else if edit.kind == "set_setting" {
                let runtime = &mut value["domains"]["runtime"];
                let key = edit.payload["key"].as_str().expect("runtime key");
                let selected = &edit.payload["value"];
                runtime["values"][key] = selected.clone();
                if let Some(settings) = runtime["settings"].as_array_mut()
                    && let Some(setting) = settings.iter_mut().find(|setting| setting["key"] == key)
                {
                    setting["value"] = selected.clone();
                }
            } else if let Some(providers) =
                value["domains"]["providers_models"]["providers"].as_array_mut()
            {
                edit.apply(providers);
            }
        }
        let value = Arc::new(value);
        self.cached = Some((source, value.clone()));
        value
    }
}

impl Edit {
    fn apply(&self, providers: &mut Vec<Value>) {
        let payload = &self.payload;
        let changes = &payload["changes"];
        let provider_id = &payload["provider_id"];
        let public_name = &payload["public_model"];
        if matches!(
            self.kind.as_str(),
            "provider.delete" | "service_provider.delete"
        ) {
            providers.retain(|provider| &provider["id"] != provider_id);
            return;
        }
        for provider in providers {
            let same_provider = &provider["id"] == provider_id;
            if same_provider
                && matches!(
                    self.kind.as_str(),
                    "provider.patch" | "service_provider.patch"
                )
            {
                let changes = if self.kind == "service_provider.patch" {
                    &payload["provider"]
                } else {
                    changes
                };
                copy_fields(provider, changes, &["enabled", "api_base"]);
                if let Some(name) = changes.get("name") {
                    provider["display_name"] = name.clone();
                }
                if let Some(endpoint) = changes.get("api_base") {
                    provider["endpoint"] = endpoint.clone();
                }
            }
            if self.kind == "provider.relay_station_update"
                && provider["relay_station_id"] == payload["id"]
            {
                provider["pending_station"] =
                    json!({"name":payload["name"],"origin":payload["origin"]});
            }
            let Some(models) = provider["models"].as_array_mut() else {
                continue;
            };
            match self.kind.as_str() {
                "model.patch" if same_provider => {
                    if let Some(model) = models.iter_mut().find(|m| m["id"] == payload["model_id"])
                    {
                        patch_model(model, changes);
                    }
                }
                "model.select_relay_resource" | "model.move_provider" if same_provider => {
                    if let Some(model) = models.iter_mut().find(|m| m["id"] == payload["model_id"])
                    {
                        if self.kind == "model.select_relay_resource" {
                            model["pending_relay_resource"] = json!({
                                "account_id":payload["account_id"], "resource_id":payload["resource_id"],
                            });
                        } else {
                            model["pending_provider_id"] =
                                payload["destination_provider_id"].clone();
                        }
                    }
                }
                "model.delete" if same_provider => {
                    models.retain(|m| m["id"] != payload["model_id"])
                }
                "model.delete_many" if same_provider => {
                    if let Some(ids) = payload["model_ids"].as_array() {
                        models.retain(|m| !ids.contains(&m["id"]));
                    }
                }
                "public.model_delete" => models.retain(|m| &m["model_name"] != public_name),
                "public.model_patch" => {
                    for model in models
                        .iter_mut()
                        .filter(|m| &m["model_name"] == public_name)
                    {
                        if let Some(name) = changes.get("name") {
                            patch_name(model, name);
                        }
                        copy_fields(model, changes, &["max_input_tokens", "description"]);
                    }
                }
                "routes.reorder_group" => {
                    let Some(ids) = payload["route_ids"].as_array() else {
                        continue;
                    };
                    for model in models
                        .iter_mut()
                        .filter(|m| &m["model_name"] == public_name)
                    {
                        if let Some(index) = ids.iter().position(|id| id == &model["id"]) {
                            model["order_mode"] = json!("manual");
                            model["order"] = json!(index);
                            model["manual_order"] = model["order"].clone();
                            model["effective_order"] = model["order"].clone();
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn copy_fields(target: &mut Value, changes: &Value, fields: &[&str]) {
    for &field in fields {
        if let Some(value) = changes.get(field) {
            target[field] = value.clone();
        }
    }
}

fn patch_name(model: &mut Value, name: &Value) {
    for field in ["model_name", "display_name", "name", "public_model"] {
        model[field] = name.clone();
    }
}

fn patch_model(model: &mut Value, changes: &Value) {
    if ["provider_key_id", "api_key_name", "account_ref"]
        .iter()
        .any(|key| changes.get(key).is_some())
    {
        model
            .as_object_mut()
            .expect("model object")
            .remove("pending_relay_resource");
    }
    copy_fields(
        model,
        changes,
        &[
            "upstream_model",
            "order_mode",
            "manual_order",
            "order",
            "max_concurrency",
            "upstream_protocol_mode",
            "upstream_url_surface",
            "remark",
            "description",
            "provider_key_id",
            "api_key_name",
            "account_ref",
        ],
    );
    if let Some(name) = changes.get("model_name").or_else(|| changes.get("name")) {
        patch_name(model, name);
    }
    if let Some(order) = changes.get("order") {
        model["effective_order"] = order.clone();
    }
    if let Some(enabled) = changes.get("model_enabled") {
        model["enabled"] = enabled.clone();
        model["model_enabled"] = enabled.clone();
    }
    if let Some(mode) = changes.pointer("/model_info_extra/mode") {
        model["model_info_extra"]["mode"] = mode.clone();
    }
}
