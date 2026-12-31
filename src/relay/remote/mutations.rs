use super::*;
use std::path::Path;

const CREATE: &str = "api_key_create";
const DELETE: &str = "api_key_delete";
const MAX_CREATES_PER_APPLY: usize = 8;
const MAX_CREATE_RECONCILES: u64 = 3;
const DEPENDENCY: Failure = (
    "relay_dependencies",
    "Remove the linked provider key before changing this station key",
);

fn linked(doc: &Value, kind: &str, account: &Value, resource: &Value) -> bool {
    matches!(kind, DELETE | "api_key_set_enabled" | "api_key_set_group")
        && doc["providers"]
            .as_object()
            .into_iter()
            .flat_map(|ps| ps.values())
            .any(|p| {
                p["x-young-router-relay-keys"]["slots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|slot| {
                        slot["source"]["resource_id"] == *resource
                            && slot["source"]["account_id"] == *account
                    })
            })
}

fn pending_for_resource(operation: &Value, account_id: &Value, resource_id: &str) -> bool {
    operation["account_id"] == *account_id
        && (operation["resource_id"] == resource_id
            || operation["remote_resource_id"] == resource_id)
        && text(&operation["state"]) != "completed"
}

pub fn kind(v: &Value) -> Option<&'static str> {
    match super::super::normalize_action(v).as_str() {
        "api_key_create" | "relay_api_key_create" | "account_api_key_create" => Some(CREATE),
        "api_key_delete" | "relay_api_key_delete" | "account_api_key_delete" => Some(DELETE),
        "api_key_update" | "relay_api_key_update" | "account_api_key_update" => {
            Some("api_key_update")
        }
        "api_key_set_group" | "relay_api_key_set_group" | "account_api_key_set_group" => {
            Some("api_key_set_group")
        }
        "api_key_set_enabled" | "relay_api_key_set_enabled" | "account_api_key_set_enabled" => {
            Some("api_key_set_enabled")
        }
        _ => None,
    }
}

fn group_id_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.trim().to_owned(),
        Value::Number(value) if value.is_i64() || value.is_u64() => value.to_string(),
        _ => String::new(),
    }
}

fn selected_group_name(groups: &Value, group_id: &Value) -> String {
    let id = group_id_text(group_id);
    groups
        .as_array()
        .and_then(|groups| groups.iter().find(|group| group["id"] == *group_id))
        .map(|group| text(&group["name"]).to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or(id)
}

fn pending_api_base(origin: &str) -> String {
    let base = origin.trim_end_matches('/');
    if let Ok(mut url) = reqwest::Url::parse(base)
        && matches!(url.host_str(), Some("eveapis.com" | "www.eveapis.com"))
        && url.set_host(Some("api.eveapis.com")).is_ok()
    {
        return format!("{}/v1", url.as_str().trim_end_matches('/'));
    }
    format!("{base}/v1")
}

fn pending_resource(account: &Value, origin: &str, resource_id: &str, changes: &Value) -> Value {
    let group_id = changes
        .get("group_id")
        .cloned()
        .unwrap_or_else(|| json!(""));
    let name = text(&changes["name"]);
    json!({
        "id":resource_id,
        "name":name,
        "api_name":name,
        "api_base":pending_api_base(origin),
        "key_hint":"",
        "enabled":changes.get("enabled") != Some(&Value::Bool(false)),
        "models":[],
        "models_observed_at":"",
        "models_group_id":"",
        "group_id":group_id,
        "group_name":selected_group_name(&account["groups"], &group_id),
    })
}

fn update_resource_preview(resource: &mut Value, groups: &Value, changes: &Value) {
    let group_changed = changes
        .get("group_id")
        .is_some_and(|group| *group != resource["group_id"]);
    let enabling =
        changes.get("enabled") == Some(&Value::Bool(true)) && resource["enabled"] != true;
    if group_changed || enabling {
        resource["models"] = json!([]);
        resource["models_observed_at"] = json!("");
        resource["models_group_id"] = json!("");
    }
    if let Some(name) = changes.get("name") {
        resource["name"] = name.clone();
        resource["api_name"] = name.clone();
    }
    if let Some(group_id) = changes.get("group_id") {
        resource["group_id"] = group_id.clone();
        resource["group_name"] = selected_group_name(groups, group_id).into();
    }
    if let Some(enabled) = changes.get("enabled") {
        resource["enabled"] = enabled.clone();
    }
}

fn merge_changes(operation: &mut Value, changes: &Value) {
    if let (Some(target), Some(source)) =
        (operation["changes"].as_object_mut(), changes.as_object())
    {
        target.extend(
            source
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
}

fn projected_resource(account: &Value, ops: &[Value], resource_id: &str) -> Option<Value> {
    let mut resource = account["resources"]
        .as_array()
        .and_then(|resources| {
            resources
                .iter()
                .find(|resource| resource["id"] == resource_id)
        })
        .cloned();
    for operation in ops {
        if !pending_for_resource(operation, &account["id"], resource_id)
            || operation["kind"] == DELETE
        {
            continue;
        }
        if operation["kind"] == CREATE && resource.is_none() {
            resource = Some(json!({
                "id":resource_id,
                "enabled":true,
                "models":[],
                "group_id":"",
                "group_name":"",
            }));
        }
        if let Some(resource) = resource.as_mut() {
            update_resource_preview(resource, &account["groups"], &operation["changes"]);
        }
    }
    resource
}

fn apply_draft_resource_change(
    doc: &mut Value,
    account_index: usize,
    resource_id: &str,
    changes: &Value,
) -> Result<(), Failure> {
    let account = list(doc, "accounts").get_mut(account_index).ok_or(BAD)?;
    let groups = account["groups"].clone();
    let resource = account["resources"]
        .as_array_mut()
        .and_then(|resources| {
            resources
                .iter_mut()
                .find(|resource| resource["id"] == resource_id)
        })
        .ok_or(BAD)?;
    update_resource_preview(resource, &groups, changes);
    Ok(())
}

fn materialize_operations_with(doc: &mut Value, ops: &[Value], apply_automatic_changes: bool) {
    for operation in ops {
        let account_id = &operation["account_id"];
        let Some(account_index) = rows(doc, "accounts")
            .iter()
            .position(|account| account["id"] == *account_id)
        else {
            continue;
        };
        if operation["automatic_grouping"] == true {
            list(doc, "accounts")[account_index]["auto_grouping"] = true.into();
        }
        let kind = text(&operation["kind"]);
        let resource_id = text(&operation["resource_id"]);
        if kind == DELETE || text(&operation["state"]) == "completed" || resource_id.is_empty() {
            continue;
        }
        let account = rows(doc, "accounts")[account_index].clone();
        if kind == CREATE {
            if account["resources"].as_array().is_some_and(|resources| {
                resources
                    .iter()
                    .any(|resource| resource["id"] == resource_id)
            }) {
                continue;
            }
            let origin = rows(doc, "stations")
                .iter()
                .find(|station| station["id"] == account["station_id"])
                .map(|station| text(&station["origin"]).to_owned())
                .unwrap_or_default();
            let Some(draft_account) = list(doc, "accounts").get_mut(account_index) else {
                continue;
            };
            if !draft_account["resources"].is_array() {
                draft_account["resources"] = json!([]);
            }
            draft_account["resources"]
                .as_array_mut()
                .unwrap()
                .push(pending_resource(
                    &account,
                    &origin,
                    resource_id,
                    &operation["changes"],
                ));
            continue;
        }
        if !apply_automatic_changes && operation["automatic_grouping"] == true {
            continue;
        }
        let groups = account["groups"].clone();
        let remote_id = text(&operation["remote_resource_id"]);
        let Some(draft_account) = list(doc, "accounts").get_mut(account_index) else {
            continue;
        };
        let Some(resource) = draft_account["resources"]
            .as_array_mut()
            .and_then(|resources| {
                resources.iter_mut().find(|resource| {
                    resource["id"] == resource_id
                        || !remote_id.is_empty() && resource["id"] == remote_id
                })
            })
        else {
            continue;
        };
        update_resource_preview(resource, &groups, &operation["changes"]);
    }
}

pub(crate) fn materialize_operations(doc: &mut Value, ops: &[Value]) {
    materialize_operations_with(doc, ops, false);
}

pub(crate) fn materialize_draft_operations(doc: &mut Value, ops: &[Value]) {
    materialize_operations_with(doc, ops, true);
}

pub(crate) fn materialize_absorbed_operations(doc: &mut Value, ops: &[Value]) {
    for operation in ops {
        if text(&operation["kind"]) != DELETE || text(&operation["state"]) == "completed" {
            continue;
        }
        let account_id = operation["account_id"].clone();
        let remote = text(&operation["remote_resource_id"]);
        let resource_id = if remote.is_empty() {
            text(&operation["resource_id"])
        } else {
            remote
        };
        if resource_id.is_empty() {
            continue;
        }
        let Some(account) = list(doc, "accounts")
            .iter_mut()
            .find(|account| account["id"] == account_id)
        else {
            continue;
        };
        if let Some(resources) = account["resources"].as_array_mut() {
            resources.retain(|resource| text(&resource["id"]) != resource_id);
        }
    }
    materialize_draft_operations(doc, ops);
}

pub(crate) fn reapply_remote_observation(doc: &mut Value, ops: &mut [Value]) {
    for operation in ops.iter_mut() {
        if text(&operation["kind"]) != DELETE || text(&operation["state"]) == "completed" {
            continue;
        }
        let account_id = operation["account_id"].clone();
        let resource_id = {
            let remote = text(&operation["remote_resource_id"]);
            if remote.is_empty() {
                text(&operation["resource_id"]).to_owned()
            } else {
                remote.to_owned()
            }
        };
        if resource_id.is_empty() {
            continue;
        }
        let Some(account) = list(doc, "accounts")
            .iter_mut()
            .find(|account| account["id"] == account_id)
        else {
            continue;
        };
        let retired = account["resources"]
            .as_array()
            .and_then(|resources| {
                resources
                    .iter()
                    .find(|resource| text(&resource["id"]) == resource_id)
            })
            .cloned();
        if operation["changes"]
            .get("group_id")
            .is_none_or(|group| text(group).is_empty())
            && let Some(retired) = retired
        {
            operation["changes"]["group_id"] = retired["group_id"].clone();
        }
        if let Some(resources) = account["resources"].as_array_mut() {
            resources.retain(|resource| text(&resource["id"]) != resource_id);
        }
    }
    for operation in ops.iter() {
        if text(&operation["state"]) == "completed" {
            continue;
        }
        let account_id = &operation["account_id"];
        let Some(account_index) = rows(doc, "accounts")
            .iter()
            .position(|account| account["id"] == *account_id)
        else {
            continue;
        };
        if operation["automatic_grouping"] == true {
            list(doc, "accounts")[account_index]["auto_grouping"] = true.into();
        }
        let operation_kind = text(&operation["kind"]);
        let base_id = text(&operation["resource_id"]);
        let remote_id = text(&operation["remote_resource_id"]);
        let resource_id = if remote_id.is_empty() {
            base_id
        } else {
            remote_id
        };
        if operation_kind == DELETE || resource_id.is_empty() {
            continue;
        }
        if operation_kind == CREATE {
            if text(&operation["state"]) != "staged" || !remote_id.is_empty() {
                continue;
            }
            let account = rows(doc, "accounts")[account_index].clone();
            if account["resources"].as_array().is_some_and(|resources| {
                resources
                    .iter()
                    .any(|resource| text(&resource["id"]) == base_id)
            }) {
                continue;
            }
            let origin = rows(doc, "stations")
                .iter()
                .find(|station| station["id"] == account["station_id"])
                .map(|station| text(&station["origin"]).to_owned())
                .unwrap_or_default();
            let Some(draft_account) = list(doc, "accounts").get_mut(account_index) else {
                continue;
            };
            if !draft_account["resources"].is_array() {
                draft_account["resources"] = json!([]);
            }
            draft_account["resources"]
                .as_array_mut()
                .unwrap()
                .push(pending_resource(
                    &account,
                    &origin,
                    base_id,
                    &operation["changes"],
                ));
            continue;
        }
        let account = rows(doc, "accounts")[account_index].clone();
        let groups = account["groups"].clone();
        let Some(resource) = list(doc, "accounts")
            .get_mut(account_index)
            .and_then(|account| account["resources"].as_array_mut())
            .and_then(|resources| {
                resources.iter_mut().find(|resource| {
                    text(&resource["id"]) == resource_id || text(&resource["id"]) == base_id
                })
            })
        else {
            continue;
        };
        update_resource_preview(resource, &groups, &operation["changes"]);
    }
}

fn requested_changes(account: &Value, kind: &str, p: &Value) -> Result<Value, Failure> {
    let account_type = text(&account["type"]);
    let groups = &account["groups"];
    let mut changes = json!({});
    if kind == CREATE {
        let name = match p.get("name") {
            None | Some(Value::Null) => {
                let count = account["resources"]
                    .as_array()
                    .map(Vec::len)
                    .unwrap_or_default();
                format!("API {}", count + 1)
            }
            Some(value) => super::super::field(value)?.to_owned(),
        };
        changes["name"] = name.into();
        changes["enabled"] = match p.get("enabled") {
            Some(value) => value.as_bool().ok_or(BAD)?.into(),
            None => true.into(),
        };
    } else if kind == "api_key_update" {
        changes["name"] = super::super::field(&p["name"])?.into()
    }
    if kind == "api_key_set_enabled" {
        changes["enabled"] = p["enabled"].as_bool().ok_or(BAD)?.into()
    }
    if kind == "api_key_set_group" || kind == CREATE && p.get("group_id").is_some() {
        let group = group_id_text(&p["group_id"]);
        if kind == "api_key_set_group"
            && (account_type == "sub2api" && group.parse::<u64>().is_err()
                || !groups
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["id"] == group)))
            || kind == CREATE
                && (account_type == "sub2api" && !group.is_empty() && group.parse::<u64>().is_err()
                    || !group.is_empty()
                        && !groups
                            .as_array()
                            .is_some_and(|items| items.iter().any(|item| item["id"] == group)))
        {
            return Err(BAD);
        }
        if kind == "api_key_set_group" || !group.is_empty() {
            changes["group_id"] = group.into();
        }
    }
    Ok(changes)
}

pub fn stage(
    doc: &mut Value,
    ops: &mut Vec<Value>,
    kind: &str,
    p: &Value,
    configs: &[&Value],
    automatic: bool,
) -> Result<Value, Failure> {
    let account_id = p.get("account_id").unwrap_or(&p["id"]);
    let account_index = rows(doc, "accounts")
        .iter()
        .position(|account| account["id"] == *account_id)
        .ok_or(BAD)?;
    let account = rows(doc, "accounts")[account_index].clone();
    if doc["version"] != 3
        || (account["auto_grouping"] == true && !automatic)
        || account["login_status"] != "signed_in"
    {
        return Err(BAD);
    }
    let aid = account["id"].clone();
    let station_id = account["station_id"].clone();
    let groups = account["groups"].clone();
    let mut changes = requested_changes(&account, kind, p)?;

    if kind == CREATE {
        if ops.len() >= 512 {
            return Err(BAD);
        }
        let rid = format!("pending-{}", super::super::id());
        let origin = rows(doc, "stations")
            .iter()
            .find(|station| station["id"] == station_id)
            .map(|station| text(&station["origin"]).to_owned())
            .unwrap_or_default();
        let known_resource_ids: Vec<Value> = account["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|resource| resource.is_object())
            .map(|resource| json!(text(&resource["id"])))
            .collect();
        let stamp = chrono::Utc::now().to_rfc3339();
        ops.push(json!({
            "id":format!("op-{}",super::super::id()),
            "kind":kind,
            "account_id":aid,
            "station_id":station_id,
            "resource_id":rid,
            "state":"staged",
            "changes":changes,
            "automatic_grouping":automatic,
            "dependency_policy":"detach",
            "known_resource_ids":known_resource_ids,
            "created_at":stamp,
            "updated_at":stamp,
        }));
        let draft_account = list(doc, "accounts").get_mut(account_index).ok_or(BAD)?;
        if !draft_account["resources"].is_array() {
            draft_account["resources"] = json!([]);
        }
        draft_account["resources"]
            .as_array_mut()
            .ok_or(BAD)?
            .push(pending_resource(&account, &origin, &rid, &changes));
        return Ok(json!({"kind":kind,"account_id":aid,"resource_id":rid}));
    }

    let resource_id = p.get("resource_id").unwrap_or(&p["key_id"]);
    let rid = super::super::field(resource_id)?;
    let stored_resource = account["resources"]
        .as_array()
        .and_then(|resources| resources.iter().find(|resource| resource["id"] == rid))
        .cloned();
    let pending_create = ops.iter().position(|operation| {
        pending_for_resource(operation, &aid, rid) && operation["kind"] == CREATE
    });
    let staged_create = pending_create.filter(|index| text(&ops[*index]["state"]) == "staged");
    if stored_resource.is_none() && staged_create.is_none() {
        return Err(BAD);
    }
    let resource = projected_resource(&account, ops, &rid).or(stored_resource);

    if kind == DELETE {
        let dependency_policy = super::super::payload_dependency_policy(p, "delete_models")?;
        if let Some(index) = staged_create {
            ops.remove(index);
            let draft_account = list(doc, "accounts").get_mut(account_index).ok_or(BAD)?;
            if let Some(resources) = draft_account["resources"].as_array_mut() {
                resources.retain(|resource| resource["id"] != rid);
            }
            return Ok(json!({
                "kind":kind,
                "account_id":aid,
                "station_id":station_id,
                "resource_id":rid,
                "dependency_policy":dependency_policy,
                "resources":[{
                    "station_id":station_id,
                    "account_id":aid,
                    "resource_id":rid,
                }],
            }));
        }
        let deleting = ops.iter().position(|operation| {
            pending_for_resource(operation, &aid, rid) && operation["kind"] == DELETE
        });
        if let Some(index) = deleting {
            if text(&ops[index]["state"]) != "staged" {
                return Err((
                    "domain_error",
                    "The selected relay API resource is already being deleted",
                ));
            }
            ops[index]["dependency_policy"] = dependency_policy.clone().into();
            ops[index]["updated_at"] = chrono::Utc::now().to_rfc3339().into();
            return Ok(json!({
                "kind":kind,
                "account_id":aid,
                "station_id":station_id,
                "resource_id":rid,
                "dependency_policy":dependency_policy,
                "resources":[{
                    "station_id":station_id,
                    "account_id":aid,
                    "resource_id":rid,
                }],
            }));
        }
        ops.retain(|operation| {
            !(operation["account_id"] == aid
                && operation["resource_id"] == rid
                && text(&operation["state"]) == "staged")
        });
        if ops.len() >= 512 {
            return Err(BAD);
        }
        changes["group_id"] = resource
            .as_ref()
            .map(|resource| text(&resource["group_id"]))
            .unwrap_or_default()
            .into();
        let stamp = chrono::Utc::now().to_rfc3339();
        ops.push(json!({
            "id":format!("op-{}",super::super::id()),
            "kind":kind,
            "account_id":aid,
            "station_id":station_id,
            "resource_id":rid,
            "state":"staged",
            "changes":changes,
            "automatic_grouping":automatic,
            "dependency_policy":dependency_policy,
            "known_resource_ids":[],
            "created_at":stamp,
            "updated_at":stamp,
        }));
        return Ok(json!({
            "kind":kind,
            "account_id":aid,
            "station_id":station_id,
            "resource_id":rid,
            "dependency_policy":dependency_policy,
            "resources":[{
                "station_id":station_id,
                "account_id":aid,
                "resource_id":rid,
            }],
        }));
    }

    if ops
        .iter()
        .any(|operation| pending_for_resource(operation, &aid, rid) && operation["kind"] == DELETE)
    {
        return Err((
            "domain_error",
            "The selected relay API resource is pending deletion",
        ));
    }
    if kind == "api_key_set_enabled" && changes["enabled"] == true {
        let group_id = resource
            .as_ref()
            .map(|resource| text(&resource["group_id"]))
            .unwrap_or_default();
        if !group_id.is_empty()
            && !groups
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["id"] == group_id))
        {
            return Err(("domain_error", "Relay API group is unavailable"));
        }
    }
    if !automatic
        && configs
            .iter()
            .any(|doc| linked(doc, kind, &aid, resource_id))
    {
        return Err(DEPENDENCY);
    }

    let operation = staged_create.or_else(|| {
        ops.iter().position(|operation| {
            pending_for_resource(operation, &aid, rid)
                && operation["kind"] == kind
                && text(&operation["state"]) == "staged"
        })
    });
    if let Some(index) = operation {
        merge_changes(&mut ops[index], &changes);
        if !automatic {
            ops[index]["automatic_grouping"] = false.into();
        }
        ops[index]["updated_at"] = chrono::Utc::now().to_rfc3339().into();
    } else {
        if ops.len() >= 512 {
            return Err(BAD);
        }
        let stamp = chrono::Utc::now().to_rfc3339();
        ops.push(json!({
            "id":format!("op-{}",super::super::id()),
            "kind":kind,
            "account_id":aid,
            "station_id":station_id,
            "resource_id":rid,
            "state":"staged",
            "changes":changes,
            "automatic_grouping":automatic,
            "dependency_policy":"detach",
            "known_resource_ids":[],
            "created_at":stamp,
            "updated_at":stamp,
        }));
    }
    apply_draft_resource_change(doc, account_index, &rid, &changes)?;
    Ok(json!({"kind":kind,"account_id":aid,"resource_id":rid}))
}

#[cfg(test)]
pub fn preview(a: &Value, ops: &[Value]) -> Value {
    let mut resources = a["resources"].as_array().cloned().unwrap_or_default();
    for op in ops.iter().filter(|op| op["account_id"] == a["id"]) {
        let id = &op["resource_id"];
        if op["kind"] == DELETE {
            resources.retain(|r| r["id"] != *id);
            continue;
        }
        if op["kind"] == CREATE && !resources.iter().any(|resource| resource["id"] == *id) {
            resources
                .push(json!({"id":id,"enabled":true,"models":[],"group_id":"","group_name":""}))
        }
        let Some(r) = resources.iter_mut().find(|r| r["id"] == *id) else {
            continue;
        };
        update_resource_preview(r, &a["groups"], &op["changes"]);
    }
    resources.into()
}

#[derive(Clone)]
pub(crate) struct AutoGroupingBaseline {
    resources: Value,
    groups: Value,
    auto_grouping: Value,
    operations: Vec<Value>,
    draft_staged: bool,
}

pub fn align(
    doc: &mut Value,
    ops: &mut Vec<Value>,
    action: &str,
    p: &Value,
    configs: &[&Value],
) -> Result<Value, Failure> {
    let mut baselines = std::collections::HashMap::new();
    let mut draft_staged = false;
    align_with_baselines(
        doc,
        ops,
        action,
        p,
        configs,
        &mut baselines,
        &mut draft_staged,
    )
}

pub(crate) fn align_with_baselines(
    doc: &mut Value,
    ops: &mut Vec<Value>,
    action: &str,
    p: &Value,
    configs: &[&Value],
    baselines: &mut std::collections::HashMap<String, AutoGroupingBaseline>,
    draft_staged: &mut bool,
) -> Result<Value, Failure> {
    let account_id = p.get("account_id").unwrap_or(&p["id"]);
    let aid = super::super::field(account_id)?;
    let account_index = rows(doc, "accounts")
        .iter()
        .position(|account| account["id"] == aid)
        .ok_or(BAD)?;
    let account = rows(doc, "accounts")[account_index].clone();
    let station_id = account["station_id"].clone();
    if action == "api_key_set_auto_grouping" {
        let enabled = p["enabled"].as_bool().ok_or(BAD)?;
        if !enabled {
            if let Some(baseline) = baselines.remove(aid) {
                let a = list(doc, "accounts").get_mut(account_index).ok_or(BAD)?;
                a["resources"] = baseline.resources;
                a["groups"] = baseline.groups;
                a["auto_grouping"] = baseline.auto_grouping;
                ops.retain(|operation| operation["account_id"] != aid);
                ops.extend(baseline.operations);
                *draft_staged = baseline.draft_staged || !ops.is_empty();
                return Ok(json!({
                    "kind":action,
                    "account_id":aid,
                    "station_id":station_id,
                    "enabled":false,
                }));
            }
        } else if account["auto_grouping"] != true {
            baselines
                .entry(aid.to_owned())
                .or_insert_with(|| AutoGroupingBaseline {
                    resources: account["resources"].clone(),
                    groups: account["groups"].clone(),
                    auto_grouping: account["auto_grouping"].clone(),
                    operations: ops
                        .iter()
                        .filter(|operation| operation["account_id"] == aid)
                        .cloned()
                        .collect(),
                    draft_staged: *draft_staged,
                });
        }
        list(doc, "accounts")[account_index]["auto_grouping"] = enabled.into();
        *draft_staged = true;
    }
    let account = rows(doc, "accounts")[account_index].clone();
    if account["auto_grouping"] != true {
        return Ok(json!({"kind":action,"account_id":aid}));
    }
    let groups = account["groups"].as_array().cloned().unwrap_or_default();
    if groups.is_empty() {
        return Ok(json!({"kind":action,"account_id":aid}));
    }
    let ids = groups
        .iter()
        .map(|g| super::super::field(&g["id"]))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    if ids.len() != groups.len() {
        return Err(BAD);
    }
    let before_resources = account["resources"].clone();
    let before_operations = ops.clone();
    let resources = account["resources"].as_array().cloned().unwrap_or_default();
    let account_operations: Vec<&Value> = ops
        .iter()
        .filter(|operation| {
            operation["account_id"] == account["id"] && text(&operation["state"]) != "completed"
        })
        .collect();
    let pending_delete_ids: std::collections::BTreeSet<String> = account_operations
        .iter()
        .filter(|operation| text(&operation["kind"]) == DELETE)
        .flat_map(|operation| {
            [
                text(&operation["resource_id"]).to_owned(),
                text(&operation["remote_resource_id"]).to_owned(),
            ]
        })
        .filter(|resource_id| !resource_id.is_empty())
        .collect();
    let retiring_group_ids: std::collections::BTreeSet<String> = account_operations
        .iter()
        .filter(|operation| text(&operation["kind"]) == DELETE)
        .map(|operation| text(&operation["changes"]["group_id"]).to_owned())
        .filter(|group_id| !group_id.is_empty())
        .collect();
    let staged_create_group_ids: std::collections::BTreeSet<String> = account_operations
        .iter()
        .filter(|operation| text(&operation["kind"]) == CREATE)
        .map(|operation| text(&operation["changes"]["group_id"]).to_owned())
        .filter(|group_id| !group_id.is_empty())
        .collect();
    let mut resources_by_group: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for resource in &resources {
        let resource_id = text(&resource["id"]);
        let group_id = text(&resource["group_id"]);
        if !resource_id.is_empty() && !group_id.is_empty() {
            resources_by_group
                .entry(group_id.to_owned())
                .or_default()
                .push(resource_id.to_owned());
        }
    }
    let orphans: Vec<(String, String)> = resources
        .iter()
        .filter_map(|resource| {
            let resource_id = text(&resource["id"]);
            let group_id = text(&resource["group_id"]);
            (!resource_id.is_empty()
                && !ids.contains(group_id)
                && !pending_delete_ids.contains(resource_id))
            .then(|| {
                (
                    resource_id.to_owned(),
                    text(&resource["name"]).trim().to_lowercase(),
                )
            })
        })
        .collect();
    let resource_by_id = |resource_id: &str| {
        resources
            .iter()
            .find(|resource| text(&resource["id"]) == resource_id)
            .cloned()
    };
    let mut adopted = std::collections::BTreeSet::new();
    let mut changes: Vec<(String, Value)> = Vec::new();
    for g in &groups {
        let gid = text(&g["id"]);
        let name = if text(&g["name"]).is_empty() {
            gid
        } else {
            text(&g["name"])
        };
        let matching = resources_by_group.get(gid).cloned().unwrap_or_default();
        if matching.is_empty() {
            if retiring_group_ids.contains(gid) || staged_create_group_ids.contains(gid) {
                continue;
            }
            let target = name.trim().to_lowercase();
            let adopted_orphan = orphans.iter().find(|(resource_id, orphan_name)| {
                !adopted.contains(resource_id)
                    && !orphan_name.is_empty()
                    && target.starts_with(orphan_name)
            });
            if let Some((resource_id, _)) = adopted_orphan {
                adopted.insert(resource_id.clone());
                let Some(primary) = resource_by_id(resource_id) else {
                    continue;
                };
                if text(&primary["group_id"]) != gid {
                    changes.push((
                        "api_key_set_group".to_owned(),
                        json!({"resource_id":resource_id,"group_id":gid}),
                    ));
                }
                if text(&primary["name"]) != name {
                    changes.push((
                        "api_key_update".to_owned(),
                        json!({"resource_id":resource_id,"name":name}),
                    ));
                }
                if primary["enabled"] != true {
                    changes.push((
                        "api_key_set_enabled".to_owned(),
                        json!({"resource_id":resource_id,"enabled":true}),
                    ));
                }
                continue;
            }
            changes.push((
                CREATE.to_owned(),
                json!({"name":name,"group_id":gid,"enabled":true}),
            ));
            continue;
        }
        let available: Vec<&String> = matching
            .iter()
            .filter(|resource_id| !pending_delete_ids.contains(*resource_id))
            .collect();
        let Some(primary_id) = available.first() else {
            continue;
        };
        for duplicate in available.iter().skip(1) {
            changes.push((
                DELETE.to_owned(),
                json!({"resource_id":duplicate,"dependency_policy":"delete_models"}),
            ));
        }
        let Some(primary) = resource_by_id(primary_id) else {
            continue;
        };
        if text(&primary["name"]) != name {
            changes.push((
                "api_key_update".to_owned(),
                json!({"resource_id":primary_id,"name":name}),
            ));
        }
        if primary["enabled"] != true {
            changes.push((
                "api_key_set_enabled".to_owned(),
                json!({"resource_id":primary_id,"enabled":true}),
            ));
        }
    }
    for (resource_id, _) in orphans
        .iter()
        .filter(|(resource_id, _)| !adopted.contains(resource_id))
    {
        changes.push((
            DELETE.to_owned(),
            json!({"resource_id":resource_id,"dependency_policy":"delete_models"}),
        ));
    }
    let mut retired = vec![];
    for (kind, mut change) in changes {
        change["account_id"] = aid.into();
        let resource_id = text(&change["resource_id"]).to_owned();
        stage(doc, ops, &kind, &change, configs, true)?;
        if kind == DELETE
            && !resource_id.is_empty()
            && ops.iter().any(|operation| {
                operation["account_id"] == aid
                    && operation["kind"] == DELETE
                    && text(&operation["resource_id"]) == resource_id
                    && text(&operation["state"]) == "staged"
            })
        {
            retired.push(json!({
                "station_id":station_id,
                "account_id":aid,
                "resource_id":resource_id,
            }));
        }
    }
    let after_account = rows(doc, "accounts")[account_index].clone();
    if action != "api_key_set_auto_grouping"
        && (before_resources != after_account["resources"]
            || before_operations.as_slice() != ops.as_slice())
    {
        *draft_staged = true;
    }
    Ok(if retired.is_empty() {
        json!({"kind":action,"account_id":aid})
    } else {
        json!({
            "kind":"api_key_auto_group_align",
            "account_id":aid,
            "station_id":station_id,
            "dependency_policy":"delete_models",
            "resources":retired,
        })
    })
}

fn journal(path: &Path) -> std::path::PathBuf {
    path.with_file_name("relay-apply-operations.json")
}
fn persist(app: &Shared, ops: &[Value]) -> Result<(), Failure> {
    app.relay_http.persist_operations(ops)
}
impl super::super::Relay {
    pub fn recover(&mut self, path: &Path) -> Result<(), Failure> {
        super::super::migrate_storage(path)?;
        let file = journal(path);
        if file.is_symlink() {
            return Err(IO);
        }
        let raw = match std::fs::read_to_string(file) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(IO),
        };
        let v: Value = serde_json::from_str(&raw).map_err(|_| IO)?;
        let ops = v["operations"]
            .as_array()
            .filter(|ops| v["version"] == 1 && ops.len() <= 512)
            .ok_or(IO)?;
        if ops.iter().any(|o| {
            kind(&o["kind"]).is_none()
                || !matches!(
                    text(&o["state"]),
                    "staged" | "failed" | "remote_applied" | "local_pending" | "completed"
                )
                || !o["changes"].is_object()
                || !o["known_resource_ids"].is_array()
        }) {
            return Err(IO);
        }
        if !ops.is_empty() {
            self.baseline = read(path)?;
            let mut doc = parse(self.baseline.as_deref())?;
            for a in list(&mut doc, "accounts") {
                if ops
                    .iter()
                    .any(|op| op["automatic_grouping"] == true && op["account_id"] == a["id"])
                {
                    a["auto_grouping"] = true.into()
                }
            }
            materialize_operations(&mut doc, &ops);
            self.draft = Some(doc);
            self.operations = ops.clone();
            self.draft_staged = !ops.is_empty();
            self.import_staged = false;
        }
        Ok(())
    }
}

fn resource_id(st: &Station, row: &Value) -> Option<String> {
    Some(format!(
        "{}-{}",
        if st.newapi { "newapi" } else { "sub2api" },
        ident(&row["id"])?
    ))
}
fn enabled(st: &Station, row: &Value) -> bool {
    matches!(text(&row["status"]), "active" | "enabled")
        || st.newapi && (row["status"] == 1 || row["status"] == "1")
}
fn group(st: &Station, row: &Value) -> String {
    ident(if st.newapi {
        &row["group"]
    } else {
        &row["group_id"]
    })
    .unwrap_or_default()
}
fn matches_changes(st: &Station, row: &Value, c: &Value) -> bool {
    c.get("name").is_none_or(|v| v == &row["name"])
        && c.get("group_id").is_none_or(|v| v == &group(st, row))
        && c.get("enabled").is_none_or(|v| v == enabled(st, row))
}
fn created_match(st: &Station, row: &Value, op: &Value) -> bool {
    let c = &op["changes"];
    resource_id(st, row).is_some_and(|id| {
        if op["remote_resource_id"].is_string() {
            op["remote_resource_id"] == id
        } else {
            c.get("name").is_none_or(|v| v == &row["name"])
                && op["known_resource_ids"]
                    .as_array()
                    .is_some_and(|list| !list.contains(&id.into()))
        }
    })
}
fn unique_created<'a>(st: &Station, rows: &'a [Value], op: &Value) -> Option<&'a Value> {
    let mut matches = rows.iter().filter(|row| created_match(st, row, op));
    let row = matches.next()?;
    matches.next().is_none().then_some(row)
}
fn confirmed(st: &Station, rows: &[Value], op: &Value) -> bool {
    if op["kind"] == CREATE {
        let expected_enabled = op["changes"]["enabled"].as_bool().unwrap_or(true);
        let candidates = rows.iter().filter(|row| {
            created_match(st, row, op)
                && matches_changes(st, row, &op["changes"])
                && enabled(st, row) == expected_enabled
        });
        candidates.count() == 1
    } else {
        let row = rows
            .iter()
            .find(|r| resource_id(st, r).is_some_and(|id| op["resource_id"] == id));
        if op["kind"] == DELETE {
            row.is_none()
        } else {
            row.is_some_and(|r| matches_changes(st, r, &op["changes"]))
        }
    }
}

fn apply_issue() -> Value {
    json!({
        "code":"relay_apply",
        "message":"Relay synchronization has work that still needs attention.",
    })
}

fn operation_pending(operation: &Value) -> bool {
    !matches!(text(&operation["state"]), "completed" | "failed")
}

fn apply_preflight(doc: &Value, ops: &[Value]) -> bool {
    for operation in ops {
        if operation["state"] == "completed" {
            continue;
        }
        let Some(account) = rows(doc, "accounts").iter().find(|account| {
            account["id"] == operation["account_id"]
                && account["station_id"] == operation["station_id"]
        }) else {
            return false;
        };
        if text(&account["session"]["cookie"]).is_empty()
            && text(&account["session"]["access_token"]).is_empty()
        {
            return false;
        }
        let kind = text(&operation["kind"]);
        if !matches!(kind, CREATE | DELETE) {
            let resource = &operation["resource_id"];
            if !account["resources"]
                .as_array()
                .is_some_and(|resources| resources.iter().any(|row| row["id"] == *resource))
            {
                return false;
            }
        }
        if kind == "api_key_set_group" {
            let group = text(&operation["changes"]["group_id"]);
            if !account["groups"]
                .as_array()
                .is_some_and(|groups| groups.iter().any(|row| text(&row["id"]) == group))
            {
                return false;
            }
        }
    }
    true
}

fn finish_partial(
    app: &Shared,
    doc: Value,
    ops: &[Value],
    total_operations: usize,
    remembered_keys: Vec<(String, String, String)>,
    domains: Value,
    revision_already_advanced: bool,
    committed_document: Option<String>,
) -> Result<Value, Failure> {
    let pending_operations = ops
        .iter()
        .filter(|operation| operation_pending(operation))
        .count();
    // The operation state has already been checkpointed before this boundary
    // is reached.  Returning the partial result is more truthful than turning
    // a post-boundary journal persistence failure into an Apply error.
    let _ = persist(app, ops);
    let mut core = app.core.lock().map_err(|_| IO)?;
    if let Some(raw) = committed_document {
        core.relay.baseline = Some(raw);
    }
    core.relay.draft = Some(doc);
    core.relay.operations = ops.to_vec();
    core.relay.auto_grouping_baselines.clear();
    for (account_id, resource_id, key) in remembered_keys {
        core.relay
            .resource_keys
            .insert((account_id, resource_id), key);
    }
    core.reset_disk_domains(app, &["relay_accounts"]);
    if !revision_already_advanced {
        core.rev += 1;
    }
    app.activity.publish(core.rev, "relay.apply");
    Ok(json!({
        "revision":core.rev,
        "applied":false,
        "status":"partial",
        "completed_operations":total_operations.saturating_sub(pending_operations),
        "pending_operations":pending_operations,
        "issues":[apply_issue()],
        "domains":domains,
    }))
}

async fn request(st: &Station, op: &Value) -> Result<(Method, String, Option<Value>), Failure> {
    let c = &op["changes"];
    let kind = text(&op["kind"]);
    let root = if st.newapi {
        "/api/token/"
    } else {
        "/api/v1/keys"
    };
    let rid = text(&op["resource_id"]);
    let suffix = rid.strip_prefix(if st.newapi { "newapi-" } else { "sub2api-" });
    let (method, url, body) = if kind == CREATE {
        let name = super::super::field(&c["name"])?;
        let mut body = json!({"name":name});
        let group = text(&c["group_id"]);
        if st.newapi {
            body["unlimited_quota"] = true.into();
            if !group.is_empty() {
                body["group"] = group.into()
            }
        } else if !group.is_empty() {
            body["group_id"] = group.parse::<u64>().map_err(|_| BAD)?.into()
        }
        (Method::POST, root.to_owned(), Some(body))
    } else {
        let id = suffix.ok_or(BAD)?;
        if id.is_empty() || matches!(id, "." | "..") || id.contains(char::is_control) {
            return Err(BAD);
        }
        let item_path = if root.ends_with('/') {
            format!("{root}{id}")
        } else {
            format!("{root}/{id}")
        };
        if kind == DELETE {
            (Method::DELETE, item_path, None)
        } else if st.newapi {
            let id = id.parse::<u64>().map_err(|_| BAD)?;
            if kind == "api_key_set_enabled" {
                (
                    Method::PUT,
                    format!("{root}?status_only=true"),
                    Some(json!({"id":id,"status":if c["enabled"].as_bool().ok_or(BAD)?{1}else{2}})),
                )
            } else {
                let row = st.get_json(&item_path).await?;
                if row["id"] != id {
                    return Err(BAD);
                }
                let changes = match kind {
                    "api_key_update" => json!({"name":super::super::field(&c["name"])?}),
                    "api_key_set_group" => json!({"group":text(&c["group_id"])}),
                    _ => return Err(BAD),
                };
                let mut body = json!({"id":id,"name":row["name"].as_str().filter(|s|!s.is_empty()).map(str::to_owned).unwrap_or_else(||format!("API {id}")),"group":group(st,&row),"allow_ips":text(&row["allow_ips"])});
                for (k, default) in [
                    ("expired_time", json!(-1)),
                    ("remain_quota", json!(0)),
                    ("unlimited_quota", json!(false)),
                    ("model_limits_enabled", json!(false)),
                    ("model_limits", json!("")),
                    ("cross_group_retry", json!(false)),
                ] {
                    body[k] = match &row[k] {
                        Value::Null => default,
                        v if default.is_number() && v.as_i64().is_some()
                            || default.is_boolean() && v.is_boolean()
                            || default.is_string() && v.is_string() =>
                        {
                            v.clone()
                        }
                        _ => return Err(BAD),
                    };
                }
                body.as_object_mut()
                    .ok_or(BAD)?
                    .extend(changes.as_object().ok_or(BAD)?.clone());
                (Method::PUT, root.to_owned(), Some(body))
            }
        } else {
            let body = match kind {
                "api_key_update" => json!({"name":super::super::field(&c["name"])?}),
                "api_key_set_enabled" => {
                    json!({"status":if c["enabled"].as_bool().ok_or(BAD)?{"active"}else{"inactive"}})
                }
                "api_key_set_group" => {
                    json!({"group_id":text(&c["group_id"]).parse::<u64>().map_err(|_|BAD)?})
                }
                _ => return Err(BAD),
            };
            (Method::PUT, item_path, Some(body))
        }
    };
    Ok((method, url, body))
}

async fn write_key(st: &Station, op: &Value) -> Result<Value, Failure> {
    let (method, path, body) = request(st, op).await?;
    let response = st
        .http
        .request(
            &st.client,
            &st.base,
            method,
            &path,
            st.headers.clone(),
            body,
        )
        .await?;
    if response.status == StatusCode::NO_CONTENT.as_u16() {
        Ok(Value::Null)
    } else {
        decode(response)
    }
}

// A single confirmed edit reads back the station's keys before updating the local cache.
pub(super) async fn save_key(
    st: &Station,
    account: &Value,
    action: &Value,
) -> Result<Vec<Value>, Failure> {
    let kind = kind(&action["type"]).ok_or(BAD)?;
    let payload = &action["payload"];
    if account["login_status"] != "signed_in" || account["auto_grouping"] == true {
        return Err(BAD);
    }
    let changes = requested_changes(account, kind, payload)?;
    let mut op = json!({"kind":kind,"changes":changes});
    let resources = rows(account, "resources");
    match kind {
        CREATE => {
            op["known_resource_ids"] = resources.iter().map(|row| row["id"].clone()).collect();
        }
        "api_key_update" => {
            let id = super::super::field(&payload["resource_id"])?;
            if !resources.iter().any(|row| row["id"] == id) {
                return Err(BAD);
            }
            op["resource_id"] = id.into();
        }
        _ => return Err(BAD),
    }
    let answer = write_key(st, &op).await?;
    let mut keys = st.keys().await?;
    if kind == CREATE {
        if let Some(id) = resource_id(st, &answer) {
            op["remote_resource_id"] = id.into();
        }
        let row = unique_created(st, &keys, &op).ok_or(FAILED)?;
        let id = resource_id(st, row).ok_or(FAILED)?;
        let mut updated = false;
        for (field, action, current) in [
            ("name", "api_key_update", row["name"].clone()),
            ("group_id", "api_key_set_group", Value::from(group(st, row))),
            (
                "enabled",
                "api_key_set_enabled",
                Value::from(enabled(st, row)),
            ),
        ] {
            if changes.get(field).is_some_and(|value| *value != current) {
                write_key(
                    st,
                    &json!({"kind":action,"resource_id":id,"changes":changes}),
                )
                .await?;
                updated = true;
            }
        }
        if updated {
            keys = st.keys().await?;
        }
    }
    if !confirmed(st, &keys, &op) {
        return Err(FAILED);
    }
    Ok(keys)
}

fn checkpoint(app: &Shared, _baseline: &Option<String>, ops: &[Value]) -> Result<(), Failure> {
    let mut core = app.core.lock().map_err(|_| IO)?;
    persist(app, ops)?;
    core.relay.operations = ops.to_vec();
    Ok(())
}

fn scheduled_batch(ops: &[Value], destructive: bool) -> Vec<usize> {
    if destructive {
        return ops
            .iter()
            .enumerate()
            .filter_map(|(index, operation)| {
                (operation["state"] == "staged" && operation["kind"] == DELETE).then_some(index)
            })
            .collect();
    }
    let mut creates = MAX_CREATES_PER_APPLY;
    let mut selected = Vec::new();
    for (index, operation) in ops.iter().enumerate() {
        if operation["state"] != "staged" || operation["kind"] != CREATE || creates == 0 {
            continue;
        }
        creates -= 1;
        selected.push(index);
    }
    for (index, operation) in ops.iter().enumerate() {
        if operation["state"] == "staged"
            && operation["kind"] != CREATE
            && operation["kind"] != DELETE
        {
            selected.push(index);
        }
    }
    selected
}

fn requests_provider_domain(p: &Value) -> bool {
    p["domain"] == "providers_models"
        || p["domains"].as_array().is_some_and(|domains| {
            domains
                .iter()
                .any(|domain| domain.as_str() == Some("providers_models"))
        })
}

fn commit_coordinated_provider(app: &Shared, projected: Option<Value>) -> Result<bool, Failure> {
    let mut core = app.core.lock().map_err(|_| IO)?;
    let before = core.rev;
    core.validate_provider_commit(app)?;
    if let Some(projected) = projected {
        core.stage_projected_with_app(Some(app), projected)?;
        // Staging advances the settings revision so an ordinary provider edit
        // is visible to revision checks.  A coordinated Apply publishes the
        // provider and relay documents once, at commit_provider_draft's
        // publish below, so roll back that provisional bump before committing.
        core.rev = before;
    }
    core.commit_provider_draft(app)?;
    Ok(core.rev != before)
}

fn journal_dependency_document(
    core: &crate::core::Core,
    operations: &[Value],
) -> Result<Option<Value>, Failure> {
    let mut grouped: std::collections::BTreeMap<String, Vec<Value>> =
        std::collections::BTreeMap::new();
    for operation in operations {
        if text(&operation["kind"]) != DELETE || text(&operation["state"]) != "staged" {
            continue;
        }
        let account_id = text(&operation["account_id"]);
        let resource_id = text(&operation["resource_id"]);
        if account_id.is_empty() || resource_id.is_empty() {
            continue;
        }
        let policy = text(&operation["dependency_policy"]);
        let policy = if policy.is_empty() { "detach" } else { policy };
        grouped.entry(policy.to_owned()).or_default().push(json!({
            "station_id":text(&operation["station_id"]),
            "account_id":account_id,
            "resource_id":resource_id,
        }));
    }
    if grouped.is_empty() {
        return Ok(None);
    }
    let before = core.projected()?;
    let mut doc = before.clone();
    for (policy, resources) in grouped {
        let normalized = match policy.as_str() {
            "delete_models" | "delete" => "delete",
            "detach" | "release" => "detach",
            "detach_disabled" => "detach_disabled",
            "rebind" => continue,
            _ => {
                return Err((
                    "relay_apply_unavailable",
                    "Linked model dependency handling is unavailable",
                ));
            }
        };
        let outcome = crate::providers::apply_relay_dependency_policy(
            &mut doc,
            &Value::Array(resources),
            normalized,
            None,
        )
        .map_err(|_| {
            (
                "relay_apply_unavailable",
                "Linked model dependency handling is unavailable",
            )
        })?;
        if outcome["issues"]
            .as_array()
            .is_some_and(|issues| !issues.is_empty())
        {
            return Err((
                "relay_apply_unavailable",
                "Linked model dependency handling could not be completed",
            ));
        }
    }
    if doc == before {
        return Ok(None);
    }
    Ok(Some(doc))
}

pub(super) async fn apply_scheduled(
    app: &Shared,
    id: &str,
    revision: u64,
) -> Result<Value, Failure> {
    let p = json!({"account_id":id,"revision":revision});
    run(app, Caller::Maintenance, &p).await
}
async fn run(app: &Shared, caller: Caller<'_>, p: &Value) -> Result<Value, Failure> {
    let maintenance = matches!(caller, Caller::Maintenance);
    let requested_provider = requests_provider_domain(p);
    let (mut baseline, mut doc, mut ops, provider_participates, mut dependency_provider_doc) = {
        let core = app.core.lock().map_err(|_| IO)?;
        if p["revision"] != core.rev {
            return Err(CONFLICT);
        }
        let current = read(&app.file)?;
        if maintenance
            && (maintenance::pending(&core.relay) != p["account_id"].as_str()
                || !core.provider_ready(&app.file))
        {
            return Err(CONFLICT);
        }
        let relay_dirty = core.relay.dirty() || core.relay.draft.is_some();
        let (baseline, draft, operations) = if relay_dirty || maintenance {
            if current != core.relay.baseline {
                return Err(CONFLICT);
            }
            (
                core.relay.baseline.clone(),
                core.relay.draft.clone().ok_or(IO)?,
                core.relay.operations.clone(),
            )
        } else {
            (current.clone(), parse(current.as_deref())?, Vec::new())
        };
        if !apply_preflight(&draft, &operations) {
            return Err(("relay_preflight_failed", "Fix the validation errors"));
        }
        let dependency_provider_doc = journal_dependency_document(&core, &operations)?;
        let staged = match &dependency_provider_doc {
            Some(doc) => doc.clone(),
            None => core.projected()?,
        };
        if operations.iter().any(|op| {
            (op["automatic_grouping"] != true || op["kind"] == DELETE)
                && linked(
                    &staged,
                    text(&op["kind"]),
                    &op["account_id"],
                    &op["resource_id"],
                )
        }) {
            return Err(DEPENDENCY);
        }
        let provider_participates = requested_provider
            || dependency_provider_doc.is_some()
            || core.provider_relay_related();
        (
            baseline,
            draft,
            operations,
            provider_participates,
            dependency_provider_doc,
        )
    };
    let mut touched = std::collections::BTreeSet::new();
    let mut remembered_keys = Vec::new();
    let mut cached_resources = std::collections::BTreeMap::new();
    for account in rows(&doc, "accounts") {
        let account_id = text(&account["id"]).to_owned();
        for resource in account["resources"].as_array().into_iter().flatten() {
            cached_resources.insert(
                (account_id.clone(), text(&resource["id"]).to_owned()),
                resource.clone(),
            );
        }
    }
    let mut retried_creates = std::collections::BTreeSet::new();
    let mut posted_creates = std::collections::BTreeSet::new();
    let initial_ops = ops.clone();
    let total_operations = ops.len();
    macro_rules! partial {
        ($partial_ops:expr, $domains:expr, $advanced:expr, $committed:expr) => {
            return finish_partial(
                app,
                doc,
                $partial_ops,
                total_operations,
                remembered_keys,
                $domains,
                $advanced,
                $committed,
            )
        };
    }
    let selected = scheduled_batch(&ops, false);
    let attempted_non_destructive = !selected.is_empty();
    macro_rules! boundary_try {
        ($expression:expr) => {
            match $expression {
                Ok(value) => value,
                Err(_) if attempted_non_destructive => {
                    partial!(&ops, json!([]), false, None)
                }
                Err(error) => return Err(error),
            }
        };
    }
    let mut completed = Vec::new();
    'execute_non_destructive: for i in selected.iter().copied() {
        let Some(a) = rows(&doc, "accounts")
            .iter()
            .find(|a| a["id"] == ops[i]["account_id"] && a["station_id"] == ops[i]["station_id"])
            .cloned()
        else {
            partial!(&ops, json!([]), false, None);
        };
        let id = text(&a["id"]);
        let _guard = app.relay_sessions.lock(id).await;
        let st = boundary_try!(Station::new(app, &doc, &a));
        let retry_metadata = ops[i]["kind"] == CREATE
            && (!text(&ops[i]["remote_resource_id"]).is_empty()
                || !text(&ops[i]["resource_id"]).starts_with("pending-"));
        if retry_metadata && ops[i]["state"] == "staged" {
            retried_creates.insert(i);
        }
        if ops[i]["state"] == "staged" && !retry_metadata {
            ops[i]["state"] = "local_pending".into();
            ops[i]["error"] = "Relay API key operation requires reconciliation".into();
            boundary_try!(checkpoint(app, &baseline, &ops));
            let (method, path, body) = match request(&st, &ops[i]).await {
                Ok(request) => request,
                Err(error) if error == RATE_LIMITED => {
                    ops[i]["state"] = "staged".into();
                    ops[i]["error"] = "".into();
                    boundary_try!(checkpoint(app, &baseline, &ops));
                    break 'execute_non_destructive;
                }
                Err(_) => {
                    ops[i]["sends"] = (ops[i]["sends"].as_u64().unwrap_or(0) + 1).into();
                    boundary_try!(checkpoint(app, &baseline, &ops));
                    continue;
                }
            };
            {
                let response = match st
                    .http
                    .request(
                        &st.client,
                        &st.base,
                        method,
                        &path,
                        st.headers.clone(),
                        body,
                    )
                    .await
                {
                    Ok(response) => Some(response),
                    Err(error) if error == RATE_LIMITED => {
                        ops[i]["state"] = "staged".into();
                        ops[i]["error"] = "".into();
                        boundary_try!(checkpoint(app, &baseline, &ops));
                        break 'execute_non_destructive;
                    }
                    Err(_) => None,
                };
                let answer = match response {
                    Some(response) if response.status == StatusCode::NO_CONTENT.as_u16() => {
                        Some(Value::Null)
                    }
                    Some(response) => match decode(response) {
                        Ok(answer) => Some(answer),
                        Err(error) if error == RATE_LIMITED => {
                            ops[i]["state"] = "staged".into();
                            ops[i]["error"] = "".into();
                            boundary_try!(checkpoint(app, &baseline, &ops));
                            break 'execute_non_destructive;
                        }
                        Err(_) => None,
                    },
                    None => None,
                };
                if let Some(answer) = answer {
                    if ops[i]["kind"] == CREATE
                        && let Some(id) = resource_id(&st, &answer)
                    {
                        ops[i]["remote_resource_id"] = id.into();
                        posted_creates.insert(i);
                    }
                    if let Some(operation) = ops[i].as_object_mut() {
                        operation.remove("sends");
                    }
                    ops[i]["state"] = "remote_applied".into();
                    if ops[i]["kind"] == CREATE {
                        ops[i]["error"] = "".into();
                    }
                    if checkpoint(app, &baseline, &ops).is_err() {
                        ops[i]["state"] = "local_pending".into();
                        ops[i]["sends"] = (ops[i]["sends"].as_u64().unwrap_or(0) + 1).into();
                        ops[i]["error"] = "Relay API key operation requires reconciliation".into();
                        partial!(&ops, json!([]), false, None);
                    }
                } else {
                    ops[i]["state"] = "local_pending".into();
                    ops[i]["sends"] = (ops[i]["sends"].as_u64().unwrap_or(0) + 1).into();
                    ops[i]["error"] = "Relay API key operation requires reconciliation".into();
                    if checkpoint(app, &baseline, &ops).is_err() {
                        partial!(&ops, json!([]), false, None);
                    }
                    continue;
                }
            }
        }
        if ops[i]["state"] != "remote_applied" {
            ops[i]["state"] = "remote_applied".into();
            boundary_try!(checkpoint(app, &baseline, &ops));
        }
    }
    if matches!(caller, Caller::Maintenance)
        && selected.iter().any(|index| {
            ops[*index]["state"] == "local_pending" && !text(&ops[*index]["error"]).is_empty()
        })
    {
        // The scheduled grouping runner leaves an ambiguous write for the
        // next maintenance pass instead of confirming it in the same Apply.
        // That keeps its report failed and the journaled batch retryable
        // across a Core restart.
        return finish_partial(
            app,
            doc,
            &ops,
            total_operations,
            remembered_keys,
            json!([]),
            false,
            None,
        );
    }
    // Reconciliation is read-only and runs after this Apply's staged writes.
    // An uncertain operation from an earlier pass must not block valid staged
    // work, matching the original execute-then-reconcile order.
    let affected_non_destructive: std::collections::BTreeSet<String> = ops
        .iter()
        .filter(|operation| {
            operation["kind"] != DELETE
                && matches!(
                    text(&operation["state"]),
                    "remote_applied" | "local_pending"
                )
        })
        .map(|operation| text(&operation["account_id"]).to_owned())
        .collect();
    let reconcile: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_index, operation)| {
            operation["kind"] != DELETE
                && affected_non_destructive.contains(text(&operation["account_id"]))
                && matches!(
                    text(&operation["state"]),
                    "failed" | "remote_applied" | "local_pending"
                )
        })
        .map(|(index, _)| index)
        .collect();
    let mut issue_count = 0usize;
    let mut failed_create_previews = Vec::new();
    for i in reconcile {
        if ops[i]["kind"] == CREATE
            && ops[i]["state"] == "failed"
            && ops[i]["reconciles"].as_u64().unwrap_or(0) >= MAX_CREATE_RECONCILES
        {
            // A terminal create was already reported before a crash prevented
            // finalize from clearing its journal entry.  Finalize it now.
            failed_create_previews.push((
                text(&ops[i]["account_id"]).to_owned(),
                text(&ops[i]["resource_id"]).to_owned(),
            ));
            continue;
        }
        let Some(account_index) = rows(&doc, "accounts").iter().position(|account| {
            account["id"] == ops[i]["account_id"] && account["station_id"] == ops[i]["station_id"]
        }) else {
            issue_count += 1;
            continue;
        };
        let account = doc["accounts"][account_index].clone();
        let id = text(&account["id"]).to_owned();
        let _guard = app.relay_sessions.lock(&id).await;
        let st = boundary_try!(Station::new(app, &doc, &account));
        let keys = match st.keys().await {
            Ok(keys) => keys,
            Err(_) => {
                if ops[i]["kind"] == CREATE {
                    ops[i]["state"] = "local_pending".into();
                    ops[i]["error"] = "Relay API key operation requires reconciliation".into();
                }
                issue_count += 1;
                continue;
            }
        };
        let created = if ops[i]["kind"] == CREATE {
            unique_created(&st, &keys, &ops[i])
        } else {
            None
        };
        if ops[i]["kind"] == CREATE {
            if let Some(resource) = created {
                if let Some(remote_id) = resource_id(&st, resource) {
                    ops[i]["resource_id"] = remote_id.clone().into();
                    ops[i]["remote_resource_id"] = remote_id.into();
                }
                let metadata_pending = posted_creates.contains(&i) || retried_creates.contains(&i);
                if !metadata_pending && !matches_changes(&st, resource, &ops[i]["changes"]) {
                    ops[i]["state"] = "staged".into();
                    ops[i]["error"] = "Relay API key change requires retry".into();
                    issue_count += 1;
                    let (resources, resource_keys) =
                        boundary_try!(st.reconciled_resources_from_rows(&account, &keys).await);
                    doc["accounts"][account_index]["resources"] = resources.into();
                    doc["accounts"][account_index]["resource_status"] = "ready".into();
                    for (resource_id, key) in resource_keys {
                        if let Some(key) = key.as_str().filter(|key| !key.trim().is_empty()) {
                            remembered_keys.push((id.clone(), resource_id, key.trim().to_owned()));
                        }
                    }
                    boundary_try!(checkpoint(app, &baseline, &ops));
                    continue;
                }
                ops[i]["state"] = "local_pending".into();
                ops[i]["error"] = "".into();
                boundary_try!(checkpoint(app, &baseline, &ops));
                completed.push(i);
                touched.insert(id);
                continue;
            }
        }
        let is_confirmed = if ops[i]["kind"] == CREATE {
            false
        } else {
            confirmed(&st, &keys, &ops[i])
        };
        if !is_confirmed {
            let create = ops[i]["kind"] == CREATE;
            if create {
                let previous = ops[i]["reconciles"]
                    .as_u64()
                    .unwrap_or(0)
                    .min(MAX_CREATE_RECONCILES);
                let seen = (previous + 1).min(MAX_CREATE_RECONCILES);
                let written_off = seen >= MAX_CREATE_RECONCILES;
                ops[i]["reconciles"] = seen.into();
                ops[i]["state"] = if written_off {
                    "failed"
                } else {
                    "local_pending"
                }
                .into();
                ops[i]["error"] = if written_off {
                    "The relay API key this operation promised was never found"
                } else {
                    "Created relay API key requires reconciliation"
                }
                .into();
                failed_create_previews.push((
                    text(&ops[i]["account_id"]).to_owned(),
                    text(&ops[i]["resource_id"]).to_owned(),
                ));
                if !written_off {
                    issue_count += 1;
                }
            } else {
                ops[i]["state"] = "staged".into();
                ops[i]["error"] = "Relay API key change requires retry".into();
                issue_count += 1;
            }
            boundary_try!(checkpoint(app, &baseline, &ops));
            continue;
        }
        ops[i]["state"] = "local_pending".into();
        ops[i]["error"] = "".into();
        boundary_try!(checkpoint(app, &baseline, &ops));
        completed.push(i);
        touched.insert(id);
    }
    for operation in &ops {
        if operation["kind"] == CREATE && operation["state"] == "failed" {
            failed_create_previews.push((
                text(&operation["account_id"]).to_owned(),
                text(&operation["resource_id"]).to_owned(),
            ));
        }
    }
    for (account_id, resource_id) in failed_create_previews {
        if let Some(account) = list(&mut doc, "accounts")
            .iter_mut()
            .find(|account| account["id"] == account_id)
            && let Some(resources) = account["resources"].as_array_mut()
        {
            resources.retain(|resource| resource["id"] != resource_id);
        }
    }
    if issue_count > 0 {
        let given_up = ops.iter().any(|operation| operation["state"] == "failed");
        if attempted_non_destructive || !given_up {
            if !attempted_non_destructive {
                let mut core = app.core.lock().map_err(|_| IO)?;
                core.relay.operations = initial_ops;
                return Err((
                    "relay_not_ready",
                    "Fix the relay connection or binding issues",
                ));
            }
            return finish_partial(
                app,
                doc,
                &ops,
                total_operations,
                remembered_keys,
                json!([]),
                false,
                None,
            );
        }
        // A pass that only drains work already written off drops the
        // non-destructive phase's issues, matching the coordinator.
        issue_count = 0;
    }
    // Read the actual key list after the last write, and verify the final intent
    // before publishing the updated account document.
    let mut metadata_failed = std::collections::BTreeSet::new();
    for id in touched {
        let idx = boundary_try!(
            rows(&doc, "accounts")
                .iter()
                .position(|a| a["id"] == id)
                .ok_or(BAD)
        );
        let a = &doc["accounts"][idx];
        let st = boundary_try!(Station::new(app, &doc, a));
        let completed_for_account: Vec<usize> = completed
            .iter()
            .copied()
            .filter(|index| ops[*index]["account_id"] == id && !metadata_failed.contains(index))
            .collect();
        for index in completed_for_account {
            ops[index]["state"] = "remote_applied".into();
            ops[index]["error"] = if ops[index]["kind"] == CREATE {
                ""
            } else {
                "Relay API key operation requires reconciliation"
            }
            .into();
        }
        let mut keys = boundary_try!(st.keys().await);
        let mut metadata_writes = Vec::new();
        for (index, op) in ops.iter().enumerate().filter(|(index, op)| {
            completed.contains(index) && op["account_id"] == id && op["kind"] == CREATE
        }) {
            let Some(row) = unique_created(&st, &keys, op) else {
                continue;
            };
            let remote_id = boundary_try!(resource_id(&st, row).ok_or(BAD));
            let cached = if retried_creates.contains(&index) {
                cached_resources
                    .get(&(id.clone(), remote_id.clone()))
                    .or_else(|| {
                        cached_resources.get(&(id.clone(), text(&op["resource_id"]).to_owned()))
                    })
            } else {
                None
            };
            let current_name = cached
                .and_then(|resource| resource.get("name"))
                .unwrap_or(&row["name"]);
            let current_group = cached
                .map(|resource| text(&resource["group_id"]).to_owned())
                .unwrap_or_else(|| group(&st, row));
            let current_enabled = cached
                .map(|resource| resource["enabled"] != false)
                .unwrap_or_else(|| enabled(&st, row));
            let changes = &op["changes"];
            if changes
                .get("name")
                .is_some_and(|name| Some(name) != Some(current_name))
            {
                metadata_writes.push((
                    index,
                    remote_id.clone(),
                    "api_key_update",
                    json!({"name": changes["name"].clone()}),
                ));
            }
            if changes
                .get("group_id")
                .is_some_and(|value| !text(value).is_empty() && text(value) != current_group)
            {
                metadata_writes.push((
                    index,
                    remote_id.clone(),
                    "api_key_set_group",
                    json!({"group_id": changes["group_id"].clone()}),
                ));
            }
            if changes.get("enabled") == Some(&Value::Bool(false)) && current_enabled {
                metadata_writes.push((
                    index,
                    remote_id,
                    "api_key_set_enabled",
                    json!({"enabled": false}),
                ));
            }
        }
        let mut metadata_succeeded = false;
        if !metadata_writes.is_empty() {
            for (index, remote_id, kind, changes) in metadata_writes {
                if metadata_failed.contains(&index) {
                    continue;
                }
                let target = json!({
                    "kind": kind,
                    "resource_id": remote_id,
                    "changes": changes,
                });
                if write_key(&st, &target).await.is_err() {
                    metadata_failed.insert(index);
                    if retried_creates.contains(&index) {
                        ops[index]["sends"] =
                            (ops[index]["sends"].as_u64().unwrap_or(0) + 1).into();
                    }
                    ops[index]["state"] = "staged".into();
                    ops[index]["error"] = "Relay API key change requires retry".into();
                    boundary_try!(checkpoint(app, &baseline, &ops));
                } else {
                    metadata_succeeded = true;
                }
            }
            let had_failure = !metadata_failed.is_empty();
            let failed_for_account = metadata_failed
                .iter()
                .any(|index| text(&ops[*index]["account_id"]) == id);
            if !failed_for_account || metadata_succeeded {
                keys = match st.keys().await {
                    Ok(keys) => keys,
                    Err(_) if had_failure => keys,
                    Err(_) if attempted_non_destructive => {
                        partial!(&ops, json!([]), false, None)
                    }
                    Err(error) => return Err(error),
                };
            }
        }
        let verify: Vec<usize> = ops
            .iter()
            .enumerate()
            .filter(|(index, operation)| {
                completed.contains(index)
                    && !metadata_failed.contains(index)
                    && operation["account_id"] == id
            })
            .map(|(index, _)| index)
            .collect();
        for &i in &verify {
            let superseded = {
                let op = &ops[i];
                ops[i + 1..].iter().any(|o| {
                    o["account_id"] == id
                        && o["resource_id"] == op["resource_id"]
                        && (o["kind"] == op["kind"] || o["kind"] == DELETE)
                })
            };
            if superseded {
                continue;
            }
            if !confirmed(&st, &keys, &ops[i]) {
                metadata_failed.insert(i);
                ops[i]["state"] = "staged".into();
                ops[i]["error"] = "Relay API key change requires retry".into();
                boundary_try!(checkpoint(app, &baseline, &ops));
            }
        }
        for index in verify {
            if !metadata_failed.contains(&index) {
                ops[index]["state"] = "local_pending".into();
                ops[index]["error"] = "".into();
            }
        }
        let failed_for_account = metadata_failed
            .iter()
            .any(|index| text(&ops[*index]["account_id"]) == id);
        let (resources, resource_keys) = if failed_for_account {
            boundary_try!(st.reconciled_resources_from_rows(a, &keys).await)
        } else {
            boundary_try!(st.resources_from_rows(a, false, &keys).await)
        };
        doc["accounts"][idx]["resources"] = resources.into();
        doc["accounts"][idx]["resource_status"] = "ready".into();
        for (resource_id, key) in resource_keys {
            if let Some(key) = key.as_str().filter(|key| !key.trim().is_empty()) {
                remembered_keys.push((id.to_owned(), resource_id, key.trim().to_owned()));
            }
        }
    }
    if !metadata_failed.is_empty() {
        return finish_partial(
            app,
            doc,
            &ops,
            total_operations,
            remembered_keys,
            json!([]),
            false,
            None,
        );
    }
    let current_disk = read(&app.file);
    if !current_disk
        .as_ref()
        .is_ok_and(|current| current == &baseline)
    {
        if attempted_non_destructive {
            return finish_partial(
                app,
                doc,
                &ops,
                total_operations,
                remembered_keys,
                json!([]),
                false,
                None,
            );
        }
        return Err(CONFLICT);
    }
    // Keep the journal if local persistence fails; another Apply reconciles
    // remote changes before attempting to publish them locally again.
    let raw = match serde_json::to_string_pretty(&crate::relay::durable_document(&doc)) {
        Ok(raw) => raw,
        Err(_) if attempted_non_destructive => {
            return finish_partial(
                app,
                doc,
                &ops,
                total_operations,
                remembered_keys,
                json!([]),
                false,
                None,
            );
        }
        Err(_) => return Err(IO),
    };
    let relay_path = crate::relay::data_path(&app.file, "relay-accounts.json");
    let mut provider_committed = false;
    let mut provider_revision_advanced = false;
    if !attempted_non_destructive && provider_participates {
        if save(&relay_path, &raw).is_err() {
            return Err(IO);
        }
        match commit_coordinated_provider(app, dependency_provider_doc.take()) {
            Ok(advanced) => {
                provider_revision_advanced = advanced;
            }
            Err(error) => {
                let restored = match baseline.as_deref() {
                    Some(previous) => save(&relay_path, previous).is_ok(),
                    None => match std::fs::remove_file(&relay_path) {
                        Ok(()) => true,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                        Err(_) => false,
                    },
                };
                if !restored {
                    return Err(("apply_failed", "Settings could not be rolled back"));
                }
                return Err(error);
            }
        }
    } else {
        if provider_participates {
            match commit_coordinated_provider(app, dependency_provider_doc.take()) {
                Ok(advanced) => {
                    provider_committed = true;
                    provider_revision_advanced = advanced;
                }
                Err(_error) if attempted_non_destructive => {
                    return finish_partial(
                        app,
                        doc,
                        &ops,
                        total_operations,
                        remembered_keys,
                        json!([]),
                        false,
                        None,
                    );
                }
                Err(error) => return Err(error),
            }
        }
        if save(&relay_path, &raw).is_err() {
            if attempted_non_destructive {
                let domains = if provider_committed {
                    json!(["providers_models"])
                } else {
                    json!([])
                };
                return finish_partial(
                    app,
                    doc,
                    &ops,
                    total_operations,
                    remembered_keys,
                    domains,
                    provider_revision_advanced,
                    None,
                );
            }
            return Err(IO);
        }
    }
    let mut raw = raw;
    baseline = Some(raw.clone());
    let committed_domains = if provider_participates {
        json!(["providers_models", "relay_accounts"])
    } else {
        json!(["relay_accounts"])
    };
    let mut committed_document = Some(raw.clone());
    macro_rules! committed_partial {
        ($partial_ops:expr) => {
            partial!(
                $partial_ops,
                committed_domains.clone(),
                provider_revision_advanced,
                committed_document.clone()
            )
        };
    }
    // Deletion is irreversible and runs only after the local document above
    // has been committed, matching the CoreStore coordinator's ordering.
    let destructive = scheduled_batch(&ops, true);
    'execute_destructive: for i in destructive {
        let Some(a) = rows(&doc, "accounts")
            .iter()
            .find(|a| a["id"] == ops[i]["account_id"] && a["station_id"] == ops[i]["station_id"])
            .cloned()
        else {
            committed_partial!(&ops);
        };
        let id = text(&a["id"]);
        let _guard = app.relay_sessions.lock(id).await;
        let st = match Station::new(app, &doc, &a) {
            Ok(station) => station,
            Err(_) => committed_partial!(&ops),
        };
        let (method, path, body) = match request(&st, &ops[i]).await {
            Ok(request) => request,
            Err(_) => committed_partial!(&ops),
        };
        ops[i]["state"] = "local_pending".into();
        ops[i]["error"] = "Relay API key operation requires reconciliation".into();
        if checkpoint(app, &baseline, &ops).is_err() {
            committed_partial!(&ops);
        }
        let response = match st
            .http
            .request(
                &st.client,
                &st.base,
                method,
                &path,
                st.headers.clone(),
                body,
            )
            .await
        {
            Ok(response) => Some(response),
            Err(error) if error == RATE_LIMITED => {
                ops[i]["state"] = "staged".into();
                ops[i]["error"] = "".into();
                if checkpoint(app, &baseline, &ops).is_err() {
                    committed_partial!(&ops);
                }
                break 'execute_destructive;
            }
            Err(_) => None,
        };
        let answer = match response {
            Some(response) if response.status == StatusCode::NO_CONTENT.as_u16() => {
                Some(Value::Null)
            }
            Some(response) => match decode(response) {
                Ok(answer) => Some(answer),
                Err(error) if error == RATE_LIMITED => {
                    ops[i]["state"] = "staged".into();
                    ops[i]["error"] = "".into();
                    if checkpoint(app, &baseline, &ops).is_err() {
                        committed_partial!(&ops);
                    }
                    break 'execute_destructive;
                }
                Err(_) => None,
            },
            None => None,
        };
        if answer.is_some() {
            if let Some(operation) = ops[i].as_object_mut() {
                operation.remove("sends");
            }
            ops[i]["state"] = "remote_applied".into();
            ops[i]["error"] = "".into();
            if checkpoint(app, &baseline, &ops).is_err() {
                ops[i]["state"] = "local_pending".into();
                ops[i]["sends"] = (ops[i]["sends"].as_u64().unwrap_or(0) + 1).into();
                ops[i]["error"] = "Relay API key operation requires reconciliation".into();
                committed_partial!(&ops);
            }
        } else {
            ops[i]["state"] = "local_pending".into();
            ops[i]["sends"] = (ops[i]["sends"].as_u64().unwrap_or(0) + 1).into();
            ops[i]["error"] = "Relay API key operation requires reconciliation".into();
            if checkpoint(app, &baseline, &ops).is_err() {
                committed_partial!(&ops);
            }
        }
    }
    let affected_destructive: std::collections::BTreeSet<String> = ops
        .iter()
        .filter(|operation| {
            operation["kind"] == DELETE
                && matches!(
                    text(&operation["state"]),
                    "remote_applied" | "local_pending"
                )
        })
        .map(|operation| text(&operation["account_id"]).to_owned())
        .collect();
    let reconcile_deletes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, operation)| {
            operation["kind"] == DELETE
                && affected_destructive.contains(text(&operation["account_id"]))
                && matches!(
                    text(&operation["state"]),
                    "failed" | "remote_applied" | "local_pending"
                )
        })
        .map(|(index, _)| index)
        .collect();
    let mut document_changed = false;
    for i in reconcile_deletes {
        let Some(account_index) = rows(&doc, "accounts").iter().position(|account| {
            account["id"] == ops[i]["account_id"] && account["station_id"] == ops[i]["station_id"]
        }) else {
            issue_count += 1;
            continue;
        };
        let account = doc["accounts"][account_index].clone();
        let id = text(&account["id"]).to_owned();
        let _guard = app.relay_sessions.lock(&id).await;
        let st = match Station::new(app, &doc, &account) {
            Ok(station) => station,
            Err(_) => committed_partial!(&ops),
        };
        let keys = match st.keys().await {
            Ok(keys) => keys,
            Err(_) => {
                issue_count += 1;
                continue;
            }
        };
        if confirmed(&st, &keys, &ops[i]) {
            ops[i]["state"] = "local_pending".into();
            ops[i]["error"] = "".into();
            let (resources, resource_keys) =
                match st.resources_from_rows(&account, false, &keys).await {
                    Ok(resources) => resources,
                    Err(_) => committed_partial!(&ops),
                };
            doc["accounts"][account_index]["resources"] = resources.into();
            doc["accounts"][account_index]["resource_status"] = "ready".into();
            for (resource_id, key) in resource_keys {
                if let Some(key) = key.as_str().filter(|key| !key.trim().is_empty()) {
                    remembered_keys.push((id.clone(), resource_id, key.trim().to_owned()));
                }
            }
            document_changed = true;
        } else {
            ops[i]["state"] = "staged".into();
            ops[i]["error"] = "Relay API key deletion requires retry".into();
            issue_count += 1;
        }
        if checkpoint(app, &baseline, &ops).is_err() {
            committed_partial!(&ops);
        }
    }
    if document_changed {
        raw = match serde_json::to_string_pretty(&crate::relay::durable_document(&doc)) {
            Ok(raw) => raw,
            Err(_) => committed_partial!(&ops),
        };
        if save(
            &crate::relay::data_path(&app.file, "relay-accounts.json"),
            &raw,
        )
        .is_err()
        {
            committed_partial!(&ops);
        }
        committed_document = Some(raw.clone());
    }
    let pending: Vec<Value> = ops
        .iter()
        .filter(|operation| {
            let state = text(&operation["state"]);
            state != "failed"
                && state != "completed"
                && !(state == "local_pending" && text(&operation["error"]).is_empty())
        })
        .cloned()
        .collect();
    let pending_operations = pending.len();
    if persist(app, &pending).is_err() {
        committed_partial!(&pending);
    }
    let mut core = app.core.lock().map_err(|_| IO)?;
    if pending.is_empty() {
        core.relay.baseline = Some(raw);
        core.relay.draft = Some(doc);
        let previous_keys = std::mem::take(&mut core.relay.resource_keys);
        core.relay = Default::default();
        core.relay.resource_keys = previous_keys;
    } else {
        core.relay.baseline = Some(raw);
        // An Apply reads the station's own account shape and persists it.  Pending
        // work stays journaled without being painted back over that answer; the
        // next explicit refresh or Apply performs the next read.
        core.relay.draft = Some(doc);
        core.relay.operations = pending.clone();
        core.relay.auto_grouping_baselines.clear();
    }
    for (account_id, resource_id, key) in remembered_keys {
        core.relay
            .resource_keys
            .insert((account_id, resource_id), key);
    }
    core.reset_disk_domains(app, &["relay_accounts"]);
    if !provider_revision_advanced {
        core.rev += 1;
    }
    app.activity.publish(core.rev, "relay.apply");
    let applied = pending_operations == 0 && issue_count == 0;
    let issues = if issue_count > 0 {
        vec![apply_issue()]
    } else {
        Vec::new()
    };
    let completed_operations = if applied {
        total_operations
    } else {
        total_operations.saturating_sub(pending_operations)
    };
    let domains = if provider_participates {
        json!(["providers_models", "relay_accounts"])
    } else {
        json!(["relay_accounts"])
    };
    Ok(
        json!({"revision":core.rev,"applied":applied,"status":if applied{"applied"}else{"partial"},"completed_operations":completed_operations,"pending_operations":pending_operations,"issues":issues,"domains":domains}),
    )
}

pub async fn apply(app: &Shared, headers: &HeaderMap, p: &Value) -> Option<Result<Value, Failure>> {
    let (pending, provider_participates) = match app.core.lock() {
        Ok(core) => (
            !core.relay.operations.is_empty(),
            requests_provider_domain(p) || core.provider_relay_related(),
        ),
        Err(_) => return Some(Err(IO)),
    };
    if pending || provider_participates {
        Some(run(app, Caller::Interactive(headers), p).await)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_batch_caps_only_staged_creates_and_runs_creates_first() {
        let mut operations: Vec<Value> = (0..10)
            .map(|index| {
                json!({
                    "kind": CREATE,
                    "state": if index == 9 { "failed" } else { "staged" },
                    "resource_id": format!("pending-{index}"),
                })
            })
            .collect();
        operations.push(json!({"kind": DELETE, "state": "staged", "resource_id": "sub2api-1"}));

        let selected = scheduled_batch(&operations, false);
        assert_eq!(selected, (0..8).collect::<Vec<_>>());
        assert_eq!(scheduled_batch(&operations, true), vec![10]);
    }

    #[test]
    fn scheduled_batch_preserves_other_operation_order_after_creates() {
        let operations = vec![
            json!({"kind": "api_key_update", "state": "staged", "resource_id": "first"}),
            json!({"kind": DELETE, "state": "staged", "resource_id": "second"}),
            json!({"kind": CREATE, "state": "failed", "resource_id": "ignored"}),
            json!({"kind": CREATE, "state": "staged", "resource_id": "created-a"}),
            json!({"kind": "api_key_set_enabled", "state": "staged", "resource_id": "third"}),
            json!({"kind": CREATE, "state": "staged", "resource_id": "created-b"}),
        ];
        assert_eq!(scheduled_batch(&operations, false), vec![3, 5, 0, 4]);
        assert_eq!(scheduled_batch(&operations, true), vec![1]);
    }
}
