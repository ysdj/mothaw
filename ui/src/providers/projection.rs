use serde_json::Value;

#[derive(Clone, Default)]
pub(super) struct RelayGroup {
    pub id: String,
    pub name: String,
    pub multiplier: Option<f64>,
}

#[derive(Clone, Default)]
pub(super) struct RelayResource {
    pub id: String,
    pub name: String,
    pub api_name: String,
    pub enabled: bool,
    pub group_id: String,
    pub group_name: String,
    pub pending_delete: bool,
}

#[derive(Clone, Default)]
pub(super) struct RelayAccount {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub origin: String,
    pub station_id: String,
    pub username: String,
    pub login_status: String,
    pub balance: Option<f64>,
    pub auto_grouping: bool,
    pub groups: Vec<RelayGroup>,
    pub resources: Vec<RelayResource>,
}

#[derive(Clone, Default)]
pub(super) struct RelayStation {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub origin: String,
    pub account_ids: Vec<String>,
}

#[derive(Clone, Default)]
pub(super) struct KeySlot {
    pub id: String,
    pub name: String,
    pub configured: bool,
    pub managed: bool,
    pub station_id: String,
    pub account_id: String,
    pub resource_id: String,
    pub source_kind: String,
}

#[derive(Clone, Default)]
pub(super) struct ProvidedRow {
    pub account_id: String,
    pub station_id: String,
    pub resource_id: String,
    pub account_prefix: String,
    pub resource_name: String,
    pub label: String,
    pub multiplier: Option<f64>,
    pub resource: RelayResource,
}

#[derive(Clone, Default)]
pub(super) struct CredentialChoice {
    pub id: String,
    pub slot_id: String,
    pub name: String,
    pub label: String,
    pub list_label: String,
    pub kind: String,
    pub station_id: String,
    pub account_id: String,
    pub resource_id: String,
    pub configured: bool,
    pub managed: bool,
    pub secret_domain: String,
    pub secret_target: String,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn field<'a>(value: &'a Value, names: &[&str]) -> &'a Value {
    names
        .iter()
        .find_map(|name| value.get(*name).filter(|value| !value.is_null()))
        .unwrap_or(&Value::Null)
}

fn normalized_origin(value: &str) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    if let Some((scheme, rest)) = trimmed.split_once("://")
        && let Some((authority, path)) = rest.split_once('/')
    {
        let authority = authority.to_ascii_lowercase();
        return format!("{scheme}://{authority}/{path}");
    }
    trimmed.to_owned()
}

fn relay_domain(snapshot: &Value) -> &Value {
    let domain = &snapshot["domains"]["relay_accounts"];
    if domain["state"]
        .as_object()
        .is_some_and(|state| !state.is_empty())
    {
        &domain["state"]
    } else {
        domain
    }
}

pub(super) fn relay_accounts(snapshot: &Value) -> Vec<RelayAccount> {
    let domain = relay_domain(snapshot);
    let raw_accounts = field(domain, &["accounts"])
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    raw_accounts
        .iter()
        .filter_map(|raw| {
            let id = text(&raw["id"]).trim().to_owned();
            if id.is_empty() {
                return None;
            }
            let groups = field(raw, &["groups"])
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|group| {
                    let id = text(&group["id"]).trim().to_owned();
                    if id.is_empty() {
                        return None;
                    }
                    let multiplier = field(group, &["multiplier", "rate_multiplier", "ratio"])
                        .as_f64()
                        .filter(|value| value.is_finite());
                    Some(RelayGroup {
                        name: {
                            let name = text(&group["name"]).trim();
                            if name.is_empty() {
                                id.clone()
                            } else {
                                name.to_owned()
                            }
                        },
                        id,
                        multiplier,
                    })
                })
                .collect();
            let raw_resources = field(raw, &["resources", "api_keys"]);
            let resources = raw_resources
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|resource| {
                    let id = text(&resource["id"]).trim().to_owned();
                    let name = text(&resource["name"]).trim().to_owned();
                    if id.is_empty() || name.is_empty() {
                        return None;
                    }
                    let api_name = {
                        let value = text(&resource["api_name"]).trim();
                        if value.is_empty() {
                            name.clone()
                        } else {
                            value.to_owned()
                        }
                    };
                    Some(RelayResource {
                        enabled: resource["enabled"] != false,
                        group_id: text(&resource["group_id"]).to_owned(),
                        group_name: text(&resource["group_name"]).to_owned(),
                        pending_delete: resource["pending_delete"] == true,
                        id,
                        name,
                        api_name,
                    })
                })
                .collect();
            Some(RelayAccount {
                id,
                kind: field(raw, &["type"])
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                label: text(&raw["label"]).trim().to_owned(),
                origin: {
                    let value = field(raw, &["origin", "base_url", "url"])
                        .as_str()
                        .unwrap_or_default()
                        .trim();
                    normalized_origin(value)
                },
                station_id: field(raw, &["station_id", "group_id", "relay_id"])
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                username: text(&raw["username"]).trim().to_owned(),
                login_status: {
                    let value = text(&raw["login_status"]).trim();
                    if value.is_empty() {
                        "unknown".into()
                    } else {
                        value.to_owned()
                    }
                },
                balance: raw["balance"].as_f64().filter(|value| value.is_finite()),
                auto_grouping: raw["auto_grouping"] == true,
                groups,
                resources,
            })
        })
        .collect()
}

pub(super) fn relay_stations(snapshot: &Value, accounts: &[RelayAccount]) -> Vec<RelayStation> {
    let domain = relay_domain(snapshot);
    let raw_stations = field(domain, &["stations", "groups"])
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut stations: Vec<RelayStation> = Vec::new();
    for raw in raw_stations {
        let origin = {
            let value = field(raw, &["origin", "base_url", "url"])
                .as_str()
                .unwrap_or_default()
                .trim();
            normalized_origin(value)
        };
        let id = field(raw, &["id", "station_id", "group_id"])
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let name = field(raw, &["name", "label"])
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if id.is_empty() && origin.is_empty() {
            continue;
        }
        if let Some(existing) = stations.iter_mut().find(|station| {
            (!id.is_empty() && station.id == id) || (!origin.is_empty() && station.origin == origin)
        }) {
            if existing.name.is_empty() && !name.is_empty() {
                existing.name = name;
            }
            if existing.origin.is_empty() && !origin.is_empty() {
                existing.origin = origin;
            }
            continue;
        }
        stations.push(RelayStation {
            id: if id.is_empty() {
                format!("station:{origin}")
            } else {
                id
            },
            kind: field(raw, &["type"])
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            name,
            origin,
            account_ids: Vec::new(),
        });
    }
    for account in accounts {
        let origin = normalized_origin(&account.origin);
        let station = stations.iter().position(|station| {
            (!account.station_id.is_empty() && station.id == account.station_id)
                || (!origin.is_empty() && station.origin == origin)
        });
        let index = station.unwrap_or_else(|| {
            let id = if account.station_id.is_empty() {
                format!("station:{origin}")
            } else {
                account.station_id.clone()
            };
            stations.push(RelayStation {
                id,
                kind: account.kind.clone(),
                name: String::new(),
                origin,
                account_ids: Vec::new(),
            });
            stations.len() - 1
        });
        if !stations[index].account_ids.contains(&account.id) {
            stations[index].account_ids.push(account.id.clone());
        }
    }
    stations
}

pub(super) fn provider_station(
    provider: &Value,
    stations: &[RelayStation],
) -> Option<RelayStation> {
    let id = text(&provider["relay_station_id"]).trim();
    if !id.is_empty()
        && let Some(station) = stations.iter().find(|station| station.id == id)
    {
        return Some(station.clone());
    }
    let origin = {
        let value = field(provider, &["endpoint", "api_base", "api_base_url"])
            .as_str()
            .unwrap_or_default();
        normalized_origin(value)
    };
    if origin.is_empty() {
        return None;
    }
    stations
        .iter()
        .find(|station| normalized_origin(&station.origin) == origin)
        .cloned()
}

pub(super) fn provider_accounts(
    provider: &Value,
    accounts: &[RelayAccount],
    stations: &[RelayStation],
) -> Vec<RelayAccount> {
    let Some(station) = provider_station(provider, stations) else {
        return Vec::new();
    };
    let origin = normalized_origin(&station.origin);
    accounts
        .iter()
        .filter(|account| {
            station.account_ids.contains(&account.id)
                || (!account.station_id.is_empty() && account.station_id == station.id)
                || (!origin.is_empty() && normalized_origin(&account.origin) == origin)
        })
        .cloned()
        .collect()
}

pub(super) fn account_display_name(account: &RelayAccount) -> String {
    if !account.username.is_empty() {
        account.username.clone()
    } else if !account.label.is_empty() {
        account.label.clone()
    } else {
        account.id.clone()
    }
}

pub(super) fn account_prefix(account: &RelayAccount) -> String {
    let display = account_display_name(account);
    match display.split_once('@') {
        Some((local, _)) if !local.is_empty() => local.to_owned(),
        Some(_) => account.id.clone(),
        None => display,
    }
}

fn resource_group_name(resource: &RelayResource, account: &RelayAccount, english: bool) -> String {
    if let Some(group) = account
        .groups
        .iter()
        .find(|group| group.id == resource.group_id)
        && !group.name.is_empty()
    {
        return group.name.clone();
    }
    if !resource.group_name.is_empty() {
        return resource.group_name.clone();
    }
    if !resource.group_id.is_empty() {
        return resource.group_id.clone();
    }
    if english {
        "Ungrouped".into()
    } else {
        "未分组".into()
    }
}

fn provided_key_name(resource: &RelayResource, account: &RelayAccount, english: bool) -> String {
    if !resource.group_id.is_empty() || !resource.group_name.is_empty() {
        resource_group_name(resource, account, english)
    } else if !resource.name.is_empty() {
        resource.name.clone()
    } else if !resource.api_name.is_empty() {
        resource.api_name.clone()
    } else if english {
        "Ungrouped".into()
    } else {
        "未分组".into()
    }
}

pub(super) fn provided_rows(
    provider: &Value,
    accounts: &[RelayAccount],
    english: bool,
) -> Vec<ProvidedRow> {
    let configured_station_id = text(&provider["relay_station_id"]).trim().to_owned();
    accounts
        .iter()
        .flat_map(|account| {
            let prefix = account_prefix(account);
            let station_id = if configured_station_id.is_empty() {
                account.station_id.clone()
            } else {
                configured_station_id.clone()
            };
            account.resources.iter().map(move |resource| {
                let resource_name = provided_key_name(resource, account, english);
                let multiplier = account
                    .groups
                    .iter()
                    .find(|group| group.id == resource.group_id)
                    .and_then(|group| group.multiplier);
                ProvidedRow {
                    account_id: account.id.clone(),
                    station_id: station_id.clone(),
                    resource_id: resource.id.clone(),
                    account_prefix: prefix.clone(),
                    label: format!("{prefix}/{resource_name}"),
                    resource_name,
                    multiplier,
                    resource: resource.clone(),
                }
            })
        })
        .collect()
}

pub(super) fn key_slots(provider: &Value) -> Vec<KeySlot> {
    provider["key_states"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|raw| {
            let id = text(&raw["id"]).trim().to_owned();
            let name = text(&raw["name"]).trim().to_owned();
            if id.is_empty() || name.is_empty() {
                return None;
            }
            Some(KeySlot {
                id,
                name,
                configured: raw["configured"] == true,
                managed: raw["managed"] == true,
                station_id: text(&raw["source"]["station_id"]).to_owned(),
                account_id: text(&raw["source"]["account_id"]).to_owned(),
                resource_id: text(&raw["source"]["resource_id"]).to_owned(),
                source_kind: {
                    let kind = text(&raw["source"]["kind"]);
                    if kind == "relay" {
                        "relay".into()
                    } else {
                        "independent".into()
                    }
                },
            })
        })
        .collect()
}

fn slot_for_row<'a>(slot: &KeySlot, rows: &'a [ProvidedRow]) -> Option<&'a ProvidedRow> {
    if slot.source_kind != "relay" {
        return None;
    }
    rows.iter().find(|row| {
        row.account_id == slot.account_id
            && row.resource_id == slot.resource_id
            && (slot.station_id.is_empty() || row.station_id == slot.station_id)
    })
}

pub(super) fn slot_label(
    slot: &KeySlot,
    rows: &[ProvidedRow],
    accounts: &[RelayAccount],
    english: bool,
) -> String {
    if slot.source_kind == "relay" {
        if let Some(row) = slot_for_row(slot, rows) {
            return row.label.clone();
        }
        if let Some(account) = accounts
            .iter()
            .find(|account| account.id == slot.account_id)
        {
            return format!("{}/{}", account_prefix(account), slot.name);
        }
    }
    api_key_display_name(&slot.name, english)
}

pub(super) fn api_key_display_name(name: &str, english: bool) -> String {
    let name = name.trim();
    if name.is_empty() {
        if english {
            "Not available".into()
        } else {
            "不可用".into()
        }
    } else if name == "default" {
        if english {
            "Default key".into()
        } else {
            "默认密钥".into()
        }
    } else {
        name.to_owned()
    }
}

fn model_slot<'a>(model: &Value, slots: &'a [KeySlot]) -> Option<&'a KeySlot> {
    let id = text(&model["provider_key_id"]).trim();
    if !id.is_empty()
        && let Some(slot) = slots.iter().find(|slot| slot.id == id)
    {
        return Some(slot);
    }
    let name = text(&model["api_key_name"]).trim();
    let mut matches = slots.iter().filter(|slot| slot.name == name);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

pub(super) fn model_key_label(
    model: &Value,
    slots: &[KeySlot],
    rows: &[ProvidedRow],
    accounts: &[RelayAccount],
    english: bool,
) -> String {
    if let Some(slot) = model_slot(model, slots) {
        return slot_label(slot, rows, accounts, english);
    }
    let name = text(&model["api_key_name"]).trim();
    if name.is_empty() {
        if english {
            "Undefined key".into()
        } else {
            "未定义密钥".into()
        }
    } else {
        api_key_display_name(name, english)
    }
}

pub(super) fn model_group_id(model: &Value, slots: &[KeySlot]) -> String {
    if let Some(slot) = model_slot(model, slots) {
        return format!("custom:{}", slot.id);
    }
    let account_ref = text(&model["account_ref"]).trim();
    if !account_ref.is_empty() {
        return format!("account:{account_ref}");
    }
    String::new()
}

pub(super) fn model_group_label(
    group_id: &str,
    provider: &Value,
    slots: &[KeySlot],
    rows: &[ProvidedRow],
    accounts: &[RelayAccount],
    english: bool,
) -> String {
    if let Some(slot_id) = group_id.strip_prefix("custom:")
        && let Some(slot) = slots.iter().find(|slot| slot.id == slot_id)
    {
        return slot_label(slot, rows, accounts, english);
    }
    if let Some(account_ref) = group_id.strip_prefix("account:") {
        let account = provider["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|account| text(&account["ref"]) == account_ref);
        if let Some(account) = account {
            let label = text(&account["label"]).trim();
            if !label.is_empty() {
                return label.to_owned();
            }
        }
        return account_ref.to_owned();
    }
    if english {
        "Undefined key".into()
    } else {
        "未定义密钥".into()
    }
}

pub(super) fn model_multiplier(
    model: &Value,
    slots: &[KeySlot],
    rows: &[ProvidedRow],
) -> Option<f64> {
    if text(&model["order_mode"]) != "relay_multiplier" {
        return None;
    }
    let slot = model_slot(model, slots)?;
    let row = slot_for_row(slot, rows)?;
    row.multiplier
}

pub(super) fn credential_choices(
    provider: &Value,
    rows: &[ProvidedRow],
    accounts: &[RelayAccount],
    english: bool,
) -> Vec<CredentialChoice> {
    let provider_id = text(&provider["id"]);
    let slots = key_slots(provider);
    let mut choices = Vec::new();
    for slot in slots
        .iter()
        .filter(|slot| !slot.managed && slot.source_kind == "independent")
    {
        let label = api_key_display_name(&slot.name, english);
        choices.push(CredentialChoice {
            id: format!("custom:{}", slot.id),
            slot_id: slot.id.clone(),
            name: slot.name.clone(),
            label: label.clone(),
            list_label: label,
            kind: "independent".into(),
            configured: slot.configured,
            managed: slot.managed,
            secret_domain: "providers_models".into(),
            secret_target: format!("{provider_id}\x1fid\x1f{}", slot.id),
            ..CredentialChoice::default()
        });
    }
    for row in rows
        .iter()
        .filter(|row| row.resource.enabled && !row.resource.pending_delete)
    {
        let slot = slots.iter().find(|slot| {
            slot.source_kind == "relay"
                && slot.account_id == row.account_id
                && slot.resource_id == row.resource_id
        });
        let prefix = if row.account_prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", row.account_prefix)
        };
        let own_name = if !row.resource_name.is_empty() {
            row.resource_name.clone()
        } else {
            row.resource.name.clone()
        };
        let source_label = if row.account_prefix.is_empty() {
            own_name
        } else {
            format!("{prefix}{own_name}")
        };
        let label = row
            .multiplier
            .map(|value| format!("{source_label} ({}x)", number(value)))
            .unwrap_or_else(|| source_label.clone());
        choices.push(CredentialChoice {
            id: slot
                .map(|slot| format!("custom:{}", slot.id))
                .unwrap_or_else(|| format!("relay:{}\x1f{}", row.account_id, row.resource_id)),
            slot_id: slot.map(|slot| slot.id.clone()).unwrap_or_default(),
            name: row.resource.name.clone(),
            label,
            list_label: source_label,
            kind: "relay".into(),
            station_id: row.station_id.clone(),
            account_id: row.account_id.clone(),
            resource_id: row.resource_id.clone(),
            configured: true,
            managed: slot.is_some_and(|slot| slot.managed),
            secret_domain: "relay_accounts".into(),
            secret_target: format!("{}:{}", row.account_id, row.resource_id),
        });
    }
    for slot in slots.iter().filter(|slot| {
        slot.source_kind == "relay"
            && !rows
                .iter()
                .any(|row| row.account_id == slot.account_id && row.resource_id == slot.resource_id)
    }) {
        let name = slot
            .account_id
            .is_empty()
            .then_some(slot.name.clone())
            .unwrap_or_else(|| {
                accounts
                    .iter()
                    .find(|account| account.id == slot.account_id)
                    .map(|account| format!("{}/{}", account_prefix(account), slot.name))
                    .unwrap_or_else(|| slot.name.clone())
            });
        choices.push(CredentialChoice {
            id: format!("orphan:{}", slot.id),
            slot_id: slot.id.clone(),
            name: slot.name.clone(),
            label: name.clone(),
            list_label: name,
            kind: "relay".into(),
            station_id: slot.station_id.clone(),
            account_id: slot.account_id.clone(),
            resource_id: slot.resource_id.clone(),
            configured: slot.configured,
            managed: slot.managed,
            secret_domain: "relay_accounts".into(),
            secret_target: format!("{}:{}", slot.account_id, slot.resource_id),
        });
    }
    choices
}

pub(super) fn key_delete_enabled(
    choice: Option<&CredentialChoice>,
    accounts: &[RelayAccount],
) -> bool {
    choice.is_some_and(|choice| {
        if choice.kind == "relay" && !choice.id.starts_with("orphan:") {
            accounts
                .iter()
                .any(|account| account.id == choice.account_id && !account.auto_grouping)
        } else {
            choice.id.starts_with("custom:") || choice.id.starts_with("orphan:")
        }
    })
}

#[cfg(test)]
mod credential_choice_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_slot_prefers_id_and_requires_an_unambiguous_name() {
        let slots = key_slots(&json!({"key_states":[
            {"id":"a","name":"shared"},
            {"id":"b","name":"shared"},
            {"id":"c","name":"unique"}
        ]}));
        assert_eq!(
            model_group_id(
                &json!({"provider_key_id":"b","api_key_name":"unique"}),
                &slots
            ),
            "custom:b"
        );
        assert_eq!(
            model_group_id(&json!({"api_key_name":"unique"}), &slots),
            "custom:c"
        );
        assert!(model_group_id(&json!({"api_key_name":"shared"}), &slots).is_empty());
    }

    #[test]
    fn orphan_relay_slot_keeps_relay_ownership_without_provider_secret_target() {
        let provider = json!({
            "id":"orphan-provider",
            "key_states":[{
                "id":"relay-slot",
                "name":"missing-resource",
                "configured":true,
                "managed":true,
                "source":{
                    "kind":"relay",
                    "station_id":"station-id",
                    "account_id":"account-id",
                    "resource_id":"resource-id"
                }
            }]
        });
        let choices = credential_choices(&provider, &[], &[], false);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].id, "orphan:relay-slot");
        assert_eq!(choices[0].kind, "relay");
        assert_eq!(choices[0].secret_domain, "relay_accounts");
        assert_eq!(choices[0].secret_target, "account-id:resource-id");
    }

    #[test]
    fn provided_key_deletion_is_available_only_when_its_account_is_manual() {
        let account = RelayAccount {
            id: "account-a".into(),
            auto_grouping: false,
            ..RelayAccount::default()
        };
        let provided = CredentialChoice {
            id: "relay:account-a:resource-a".into(),
            kind: "relay".into(),
            account_id: "account-a".into(),
            ..CredentialChoice::default()
        };
        assert!(key_delete_enabled(
            Some(&provided),
            std::slice::from_ref(&account)
        ));
        let imported = CredentialChoice {
            id: "custom:slot-a".into(),
            ..provided.clone()
        };
        assert!(key_delete_enabled(
            Some(&imported),
            std::slice::from_ref(&account)
        ));
        let mut automatic = account;
        automatic.auto_grouping = true;
        assert!(!key_delete_enabled(Some(&provided), &[automatic]));
        let automatic_imported = CredentialChoice {
            id: "custom:slot-a".into(),
            ..provided.clone()
        };
        let auto_account = RelayAccount {
            id: "account-a".into(),
            auto_grouping: true,
            ..RelayAccount::default()
        };
        assert!(!key_delete_enabled(
            Some(&automatic_imported),
            &[auto_account]
        ));
        assert!(!key_delete_enabled(Some(&provided), &[]));
    }
}

fn number(value: f64) -> String {
    let mut value = value.to_string();
    if value.contains('.') {
        while value.ends_with('0') {
            value.pop();
        }
        if value.ends_with('.') {
            value.pop();
        }
    }
    value
}
