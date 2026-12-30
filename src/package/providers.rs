//! Conversion between the sensitive provider editor draft and its pair of YAML documents.
use super::{INVALID, Pair};
use crate::{
    config::{is_upstream_model_prefix, text},
    core::Failure,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

type Result<T> = std::result::Result<T, Failure>;
const SLOTS: &str = "x-young-router-relay-keys";
const SOURCE: &str = "x-young-router-provider-source";
const AUTH: &str = "x-young-router-provider-auth";
const CHANNEL: &str = "x-young-router-provider-channel";
const KEY_ID: &str = "x-young-router-provider-key-id";
const BINDING: &str = "x-young-router-key-binding";
const ENABLED: &str = "x-young-router-model-enabled";
const ORDER: &str = "x-young-router-manual-order";
const MODE: &str = "x-young-router-order-mode";
const DESCRIPTION: &str = "description";
const REMARK: &str = "remark";
const ACCOUNT: &str = "x-young-router-account-ref";
const ROW: &str = "x-young-router-credential-route";
const CATALOG: &str = "x-young-router-relay-catalog-mode";
const SOURCE_MODEL: &str = "x-young-router-relay-source-model";
const IMAGE: &str = "supports_responses_image_generation_tool";
const SIDE: &str = "disabled_model_list";

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn scalar(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}
fn default<'a>(s: &'a str, otherwise: &'a str) -> &'a str {
    if s.is_empty() { otherwise } else { s }
}
fn extras(v: &Value, owned: &[&str]) -> Result<Value> {
    if v.is_null() {
        return Ok(json!({}));
    }
    let mut map = v.as_object().ok_or(INVALID)?.clone();
    for key in owned {
        map.shift_remove(*key);
    }
    Ok(Value::Object(map))
}
fn number(s: &str) -> Result<Value> {
    if let Ok(n) = s.parse::<i64>() {
        return Ok(n.into());
    }
    let n = s
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .ok_or(INVALID)?;
    if n.fract() == 0. && n.abs() < i64::MAX as f64 {
        Ok((n as i64).into())
    } else {
        Ok(n.into())
    }
}
fn concurrency(v: &Value) -> Result<Value> {
    let raw = scalar(v);
    if raw.trim().is_empty() {
        return Ok(Value::Null);
    }
    let cap = number(raw.trim())?;
    cap.as_u64().filter(|c| *c <= 4096).ok_or(INVALID)?;
    Ok(cap)
}
fn protocol<'a>(model: &str, info: &'a Value) -> Result<(&'a str, &'a str)> {
    let lower = model.to_ascii_lowercase();
    let raw = lower
        .strip_prefix("openai/")
        .or_else(|| lower.strip_prefix("anthropic/"))
        .unwrap_or(&lower);
    let tokens: Vec<_> = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let gpt = tokens.first() == Some(&"gpt")
        && !tokens
            .iter()
            .any(|t| matches!(*t, "imagen" | "image" | "dall" | "dalle"));
    let wire = match text(&info["upstream_url_surface"]) {
        "" if tokens.contains(&"claude") || tokens.contains(&"anthropic") => "anthropic",
        "" if gpt => "openai/responses",
        "" => "openai/chat",
        s @ ("openai/chat" | "openai/responses" | "anthropic") => s,
        _ => return Err(INVALID),
    };
    let mode = match text(&info["upstream_protocol_mode"]) {
        "" if wire == "anthropic" || gpt && wire == "openai/responses" => "fixed",
        "" => "fallback",
        s @ ("fixed" | "fallback") => s,
        _ => return Err(INVALID),
    };
    Ok((wire, mode))
}
fn metadata(s: &str) -> Result<&str> {
    if s.is_empty() || s.len() > 256 || s.contains(['\0', '\r', '\n']) {
        Err(INVALID)
    } else {
        Ok(s)
    }
}
fn key(provider: &str, name: &str, value: &str, slot: &Value) -> Result<Value> {
    let name = metadata(name)?;
    let id = if text(&slot["id"]).is_empty() {
        let digest = Sha256::digest(format!(
            "young-router-provider-key-v1\x1f{provider}\x1f{name}"
        ));
        format!("provider-slot-{}", &format!("{digest:x}")[..32])
    } else {
        metadata(text(&slot["id"]))?.to_owned()
    };
    let raw = &slot["source"];
    let source = match text(&raw["kind"]) {
        "" | "independent"
            if raw.is_null()
                || raw
                    .as_object()
                    .is_some_and(|o| o.keys().all(|k| k == "kind")) =>
        {
            json!({"kind":"independent"})
        }
        "relay" if raw.as_object().is_some_and(|o| o.len() == 4) => {
            json!({"kind":"relay","station_id":metadata(text(&raw["station_id"]))?,"account_id":metadata(text(&raw["account_id"]))?,"resource_id":metadata(text(&raw["resource_id"]))?})
        }
        _ => return Err(INVALID),
    };
    Ok(json!({"id":id,"name":name,"value":value,"source":source}))
}
fn slots(keys: &[Value]) -> Value {
    let slots: Vec<_> = keys
        .iter()
        .map(|k| json!({"id":k["id"],"api_key_name":k["name"],"source":k["source"]}))
        .collect();
    json!({"version":1,"slots":slots})
}
fn read_provider(name: &str, p: &Value) -> Result<Value> {
    let mut extra = extras(p, &["enabled", "api_base", "api_keys", "auth_accounts"])?;
    let channel = extra
        .get(CHANNEL)
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let stored = list(&p[SLOTS]["slots"]);
    let mut keys = vec![];
    let mut seen = HashSet::new();
    for item in list(&p["api_keys"]) {
        let label = text(&item["name"]);
        let slot = stored
            .iter()
            .find(|s| s["api_key_name"] == label)
            .unwrap_or(item);
        if !seen.insert(label) {
            return Err(INVALID);
        }
        keys.push(key(name, label, text(&item["value"]), slot)?);
    }
    for slot in stored {
        let label = text(&slot["api_key_name"]);
        if seen.insert(label) {
            keys.push(key(name, label, "", slot)?);
        }
    }
    extra[SLOTS] = slots(&keys);
    let auth_kind = default(text(&p[AUTH]["kind"]), "api_key");
    let credential = text(&p[AUTH]["credential_ref"]);
    let mut accounts:Vec<_>=list(&p["auth_accounts"]).iter().filter(|a|!text(&a["ref"]).is_empty()).map(|a|json!({"ref":text(&a["ref"]),"label":text(&a["label"]),"enabled":a["enabled"]!=false})).collect();
    if accounts.is_empty() && auth_kind == "openai_login" && !credential.is_empty() {
        accounts.push(json!({"ref":credential,"label":"","enabled":true}));
    }
    Ok(json!({
        "name":name,"enabled":p["enabled"]!=false,"api_base":text(&p["api_base"]),
        "api_key":keys.first().map(|k|text(&k["value"])).unwrap_or_default(),
        "api_keys":keys,"auth_accounts":accounts,"models":[],"extra":extra,
        "provider_type":default(text(&p[SOURCE]["kind"]),"custom"),
        "relay_station_id":text(&p[SOURCE]["station_id"]),"auth_kind":auth_kind,"auth_credential_ref":credential,
        "channel":channel
    }))
}

fn inferred_label(keys: &[Value], model: &str) -> String {
    let label = model
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.'))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let base = default(&label[..label.len().min(40)], "imported");
    let mut label = base.to_owned();
    let mut n = 2;
    while keys.iter().any(|k| k["name"] == label) {
        label = format!("{base}-{n}");
        n += 1;
    }
    label
}

fn read_model(
    p: &mut Value,
    row: &Value,
    active: bool,
    seen: &mut HashSet<(String, String)>,
) -> Result<()> {
    let params = &row["litellm_params"];
    let info = &row["model_info"];
    let name = text(&row["model_name"]);
    let upstream = text(&params["model"]);
    let provider = text(&p["name"]).to_owned();
    let secret = text(&params["api_key"]);
    let mut base = text(&params["api_base"]);
    if base == text(&p["api_base"]) {
        base = "";
    }
    let login = p["auth_kind"] == "openai_login";
    if !login && text(&p["api_base"]).is_empty() {
        p["api_base"] = base.into();
    }
    let account = secret
        .strip_prefix("young-router-auth:")
        .unwrap_or_default()
        .trim();
    if !account.is_empty()
        && !list(&p["auth_accounts"])
            .iter()
            .any(|a| a["ref"] == account)
    {
        if p["auth_accounts"].is_null() {
            p["auth_accounts"] = json!([]);
        }
        p["auth_accounts"]
            .as_array_mut()
            .ok_or(INVALID)?
            .push(json!({"ref":account,"label":"","enabled":true}));
    }
    let mut row_id = text(&info[ROW]).to_lowercase();
    if row_id.is_empty() && login {
        row_id = format!(
            "{name}\x1f{}",
            upstream.split_once('/').map_or(upstream, |(_, v)| v)
        );
    }
    if !row_id.is_empty() && !seen.insert((provider.clone(), row_id.clone())) {
        return Ok(());
    }
    let mut id = text(&info[KEY_ID]).to_owned();
    let mut label = text(&info["api_key_name"]).to_owned();
    let keys = p["api_keys"].as_array_mut().ok_or(INVALID)?;
    if info[BINDING] == "unbound" {
        id.clear();
        label.clear();
    } else if let Some(bound) = keys
        .iter()
        .find(|k| k["id"] == id)
        .or_else(|| keys.iter().find(|k| k["name"] == label))
    {
        label = text(&bound["name"]).to_owned();
        id = text(&bound["id"]).to_owned();
    } else if id.is_empty() && label.is_empty() && account.is_empty() && !secret.is_empty() {
        if let Some(bound) = keys.iter().find(|k| k["value"] == secret) {
            label = text(&bound["name"]).to_owned();
            id = text(&bound["id"]).to_owned();
        } else {
            label = inferred_label(keys, name);
            let new = key(&provider, &label, secret, &Value::Null)?;
            id = text(&new["id"]).to_owned();
            keys.push(new);
            let metadata = slots(keys);
            p["extra"][SLOTS] = metadata;
        }
    }
    let order = scalar(&info["order"]);
    let tier = scalar(&params["order"]);
    let order = default(order.trim(), default(tier.trim(), "0"));
    let manual = scalar(&info[ORDER]);
    let (surface, mode) = protocol(upstream, info)?;
    let enabled = info[ENABLED].as_bool().unwrap_or(active) && row["enabled"] != false;
    let model = json!({
        "enabled":enabled,"model_enabled":enabled,"max_input_tokens":info["max_input_tokens"].as_u64().filter(|n|*n>0),
        "provider":provider,"model_name":name,"litellm_model":upstream,"api_base":base,"api_key":secret,
        "api_key_name":label,"provider_key_id":id,"account_ref":default(account,text(&info[ACCOUNT])),
        "catalog_mode":default(text(&info[CATALOG]),"independent"),"source_model_id":text(&info[SOURCE_MODEL]),
        "order_mode":default(text(&info[MODE]),"manual"),"manual_order":default(manual.trim(),order),
        "effective_order":number(order)?,"order":order,"ssl_verify":scalar(&params["ssl_verify"]),
        "ssl_verify_present":params.get("ssl_verify").is_some(),"deployment_id":default(&row_id,text(&info["id"])),
        "credential_row_id":text(&info[ROW]),"supports_responses_image_generation_tool":info[IMAGE]==true,
        "supports_responses_image_generation_tool_present":info.get(IMAGE).is_some(),
        "upstream_url_surface":surface,"upstream_protocol_mode":mode,"max_concurrency":concurrency(&info["max_concurrency"])?,
        "description":scalar(&info[DESCRIPTION]),"remark":scalar(&info[REMARK]),"entry_extra":extras(row,&["model_name","litellm_params","model_info"])?,
        "litellm_extra":extras(params,&["model","api_base","api_key","order","ssl_verify"])?,
        "model_info_extra":extras(info,&["id","provider","route_key",ROW,ACCOUNT,"api_key_name",KEY_ID,CATALOG,SOURCE_MODEL,MODE,ORDER,"order",IMAGE,"upstream_protocol_mode","upstream_url_surface","supported_upstream_url_surfaces","x-young-router-upstream-url-surface-order",ENABLED,"max_concurrency",DESCRIPTION,REMARK,"max_input_tokens"])?
    });
    p["models"].as_array_mut().ok_or(INVALID)?.push(model);
    Ok(())
}
fn documents(pair: &Pair) -> Result<(Value, Value)> {
    let mut main: Value = serde_yaml::from_str(&pair.config).map_err(|_| INVALID)?;
    let mut side = pair
        .disabled
        .as_deref()
        .map(serde_yaml::from_str)
        .transpose()
        .map_err(|_| INVALID)?
        .unwrap_or_else(|| json!({SIDE:[]}));
    for (doc, key) in [(&mut main, "model_list"), (&mut side, SIDE)] {
        if let Some(Value::Array(rows)) = doc.get_mut(key) {
            crate::config::migrate_model_descriptions(rows);
        }
    }
    Ok((main, side))
}

fn editor(main: &Value, side: &Value) -> Result<Value> {
    let mut providers = vec![];
    let mut indexes = HashMap::new();
    let mut by_id = HashMap::new();
    let mut by_pair = HashMap::new();
    let mut by_key = HashMap::new();
    let mut by_base = HashMap::new();
    if let Some(raw) = main.get("providers") {
        for (name, p) in raw.as_object().ok_or(INVALID)? {
            let provider = read_provider(name, p)?;
            let idx = providers.len();
            indexes.insert(name.clone(), idx);
            let base = text(&provider["api_base"]);
            if !base.is_empty() {
                by_base.entry(base.to_owned()).or_insert(idx);
            }
            for key in list(&provider["api_keys"]) {
                let secret = text(&key["value"]);
                if !secret.is_empty() {
                    by_id.insert(text(&key["id"]).to_owned(), idx);
                    by_key.entry(secret.to_owned()).or_insert(idx);
                    if !base.is_empty() {
                        by_pair
                            .entry((base.to_owned(), secret.to_owned()))
                            .or_insert(idx);
                    }
                }
            }
            providers.push(provider);
        }
    }
    let lone = (providers.len() == 1).then_some(0);
    let mut rows = HashSet::new();
    for (active, entries) in [(true, &main["model_list"]), (false, &side[SIDE])] {
        for row in entries.as_array().ok_or(INVALID)? {
            let info = &row["model_info"];
            let name = text(&info["provider"]);
            let base = text(&row["litellm_params"]["api_base"]);
            let secret = text(&row["litellm_params"]["api_key"]);
            let found = by_id.get(text(&info[KEY_ID])).copied().or_else(|| {
                if !name.is_empty() {
                    return indexes.get(name).copied();
                }
                by_pair
                    .get(&(base.to_owned(), secret.to_owned()))
                    .or_else(|| by_key.get(secret))
                    .or_else(|| by_base.get(base))
                    .copied()
                    .or(lone)
                    .or_else(|| indexes.get(name).copied())
            });
            let idx = if let Some(index) = found {
                index
            } else {
                let idx = providers.len();
                let keys = if secret.is_empty() {
                    vec![]
                } else {
                    vec![key(
                        name,
                        default(text(&info["api_key_name"]), "default"),
                        secret,
                        &json!({"id":info[KEY_ID]}),
                    )?]
                };
                providers.push(json!({"name":name,"enabled":true,"api_base":base,"api_key":secret,"api_keys":keys,"models":[],"extra":{SLOTS:slots(&keys)}}));
                indexes.insert(name.to_owned(), idx);
                idx
            };
            read_model(&mut providers[idx], row, active, &mut rows)?;
        }
    }
    Ok(Value::Array(providers))
}
pub(super) fn export(pair: &Pair) -> Result<Value> {
    let (main, side) = documents(pair)?;
    editor(&main, &side)
}

fn base_url(raw: &str) -> String {
    let raw = raw.trim_end_matches('/');
    if raw.is_empty() || raw.starts_with("os.environ/") {
        return raw.into();
    }
    let mut url = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let lower = url.to_lowercase();
    if ![
        "/v1",
        "/openai",
        "/anthropic",
        "/completions",
        "/images/generations",
        "/responses",
        "/messages",
        "/models",
    ]
    .iter()
    .any(|end| lower.ends_with(end))
    {
        url.push_str("/v1");
    }
    url
}
fn write_provider(p: &Value, ids: &mut HashSet<String>) -> Result<(Value, Vec<Value>)> {
    let name = text(&p["name"]);
    let mut raw = extras(
        &p["extra"],
        &[
            "enabled",
            "api_base",
            "api_keys",
            "auth_accounts",
            SLOTS,
            AUTH,
            SOURCE,
            CHANNEL,
        ],
    )?;
    if p["enabled"] == false {
        raw["enabled"] = false.into();
    }
    let base = base_url(text(&p["api_base"]));
    if !base.is_empty() {
        raw["api_base"] = base.into();
    }
    let mut keys = vec![];
    let mut labels = HashSet::new();
    let mut configured = vec![];
    for entry in p["api_keys"].as_array().ok_or(INVALID)? {
        let label = text(&entry["name"]);
        let value = entry["value"].as_str().ok_or(INVALID)?;
        let item = key(name, label, value, entry)?;
        if !labels.insert(label) || !ids.insert(text(&item["id"]).to_owned()) {
            return Err(INVALID);
        }
        if !value.is_empty() {
            configured.push(json!({"name":label,"value":value}));
        }
        keys.push(item);
    }
    if !configured.is_empty() {
        raw["api_keys"] = configured.into();
    }
    raw[SLOTS] = slots(&keys);
    let mut accounts = vec![];
    for item in list(&p["auth_accounts"]) {
        let mut account = json!({"ref":metadata(text(&item["ref"]))?});
        if !text(&item["label"]).is_empty() {
            account["label"] = text(&item["label"]).into();
        }
        if item["enabled"] == false {
            account["enabled"] = false.into();
        }
        accounts.push(account);
    }
    if !accounts.is_empty() {
        raw["auth_accounts"] = accounts.into();
    }
    let station = text(&p["relay_station_id"]);
    raw[SOURCE] = match text(&p["provider_type"]) {
        "relay" => json!({"kind":"relay","station_id":metadata(station)?}),
        "" | "custom" if station.is_empty() => json!({"kind":"custom"}),
        _ => return Err(INVALID),
    };
    let credential = text(&p["auth_credential_ref"]);
    match text(&p["auth_kind"]) {
        "" | "api_key" if credential.is_empty() => (),
        kind @ ("openai_login"
        | "workbuddy_login"
        | "workbuddy_global_login"
        | "our_free_model_login") => {
            if !credential.is_empty() {
                metadata(credential)?;
            }
            raw[AUTH] = json!({"kind":kind,"credential_ref":credential});
        }
        _ => return Err(INVALID),
    }
    if let Some(channel) = p.get("channel") {
        let tag = channel.as_str().ok_or(INVALID)?.trim();
        if tag.len() > 32
            || !tag
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(INVALID);
        }
        if tag.is_empty() {
            raw.as_object_mut().unwrap().shift_remove(CHANNEL);
        } else {
            raw[CHANNEL] = tag.to_lowercase().into();
        }
    }
    keys.retain(|k| !text(&k["value"]).is_empty());
    Ok((raw, keys))
}
fn adapter(upstream: &str, wire: &str, login: bool) -> Result<String> {
    let name = match upstream.split_once('/') {
        Some(("openai" | "chatgpt" | "anthropic", rest)) => rest.trim(),
        Some((prefix, _)) if is_upstream_model_prefix(prefix) => {
            return Ok(upstream.into());
        }
        _ => upstream,
    };
    if name.is_empty() {
        return Err(INVALID);
    }
    let prefix = if login {
        "chatgpt"
    } else if wire == "anthropic" {
        "anthropic"
    } else {
        "openai"
    };
    Ok(format!("{prefix}/{name}"))
}
fn valid_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
fn deployment_id(id: &str, used: &mut HashSet<String>) -> String {
    if valid_id(id) && used.insert(id.to_owned()) {
        return id.to_owned();
    }
    loop {
        let new = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
        if used.insert(new.clone()) {
            return new;
        }
    }
}
fn orders(model: &Value) -> Result<(Value, Value)> {
    let manual = scalar(model.get("manual_order").unwrap_or(&model["order"]));
    let manual = number(default(manual.trim(), "0"))?;
    let order = match text(&model["order_mode"]) {
        "" | "manual" => manual.clone(),
        "relay_multiplier" => number(scalar(&model["effective_order"]).trim())?,
        _ => return Err(INVALID),
    };
    Ok((manual, order))
}

fn write_model(
    p: &Value,
    keys: &[Value],
    model: &Value,
    used: &mut HashSet<String>,
    tier: usize,
) -> Result<(bool, Value)> {
    let provider = text(&p["name"]);
    let public = text(&model["model_name"]);
    if public.is_empty() {
        return Err(INVALID);
    }
    let enabled = model.get("model_enabled").unwrap_or(&model["enabled"]) != false;
    let active = enabled && p["enabled"] != false;
    let mut entry = extras(&model["entry_extra"], &["enabled"])?;
    let mut params = extras(
        &model["litellm_extra"],
        &["api_key", "api_base", "ssl_verify"],
    )?;
    let mut info = extras(
        &model["model_info_extra"],
        &[
            BINDING,
            ROW,
            ACCOUNT,
            "api_key_name",
            KEY_ID,
            CATALOG,
            SOURCE_MODEL,
            DESCRIPTION,
            REMARK,
            IMAGE,
            "max_concurrency",
            "max_input_tokens",
        ],
    )?;
    let key_id = text(&model["provider_key_id"]);
    let mut label = text(&model["api_key_name"]);
    let login = p["auth_kind"] == "openai_login";
    let mut base = base_url(text(&p["api_base"]));
    let mut account = "";
    let mut credential = "";
    if !key_id.is_empty() || !label.is_empty() {
        let bound = keys.iter().find(|k| {
            if !key_id.is_empty() {
                k["id"] == key_id
            } else {
                k["name"] == label
            }
        });
        if let Some(k) = bound {
            label = text(&k["name"]);
            credential = text(&k["id"]);
            info[KEY_ID] = k["id"].clone();
            info["api_key_name"] = k["name"].clone();
            params["api_key"] = k["value"].clone();
            if login && base.is_empty() {
                base = "https://api.openai.com/v1".into();
            }
        } else if active {
            return Err(INVALID);
        } else {
            if !key_id.is_empty() {
                info[KEY_ID] = key_id.into();
            }
            if !label.is_empty() {
                info["api_key_name"] = label.into();
            }
        }
    } else {
        info[BINDING] = "unbound".into();
        if login {
            let named = text(&model["account_ref"]);
            let accounts = list(&p["auth_accounts"]);
            account = if accounts.is_empty() {
                text(&p["auth_credential_ref"])
            } else {
                text(
                    &accounts
                        .iter()
                        .find(|a| a["enabled"] != false && (named.is_empty() || a["ref"] == named))
                        .ok_or(INVALID)?["ref"],
                )
            };
            if account.is_empty() || !named.is_empty() && named != account {
                return Err(INVALID);
            }
            credential = account;
            params["api_key"] = format!("young-router-auth:{account}").into();
            info[ACCOUNT] = account.into();
        } else {
            let secret = default(
                text(&model["api_key"]),
                keys.first().map(|k| text(&k["value"])).unwrap_or_default(),
            );
            if !secret.is_empty() {
                params["api_key"] = secret.into();
            }
        }
    }
    let upstream = text(&model["litellm_model"]);
    let (surface, mode) = protocol(upstream, model)?;
    let wire_model = adapter(upstream, surface, !account.is_empty())?;
    let address = base_url(default(text(&model["api_base"]), &base));
    if !address.is_empty() {
        params["api_base"] = address.into();
    }
    params["model"] = wire_model.clone().into();
    params["order"] = tier.into();
    if model["ssl_verify_present"] == true {
        let verify = scalar(&model["ssl_verify"]);
        let verify = verify.trim();
        if !verify.is_empty() {
            params["ssl_verify"] = match verify.to_ascii_lowercase().as_str() {
                "true" => true.into(),
                "false" => false.into(),
                _ => verify.into(),
            };
        }
    }
    let mut id = text(&model["deployment_id"]).to_lowercase();
    if login {
        if valid_id(&id) {
            info[ROW] = id.clone().into();
        }
        let digest = Sha256::digest(
            [
                "young-router-credential-route-v2",
                &id,
                public,
                upstream,
                credential,
            ]
            .join("\x1f"),
        );
        id = format!("{digest:x}")[..8].to_owned();
    }
    info["id"] = deployment_id(&id, used).into();
    info["provider"] = provider.into();
    let mut parts = vec![
        format!("model={public}"),
        format!("provider={provider}"),
        format!("upstream={wire_model}"),
    ];
    if let Ok(url) = reqwest::Url::parse(&base)
        && let Some(host) = url.host_str()
    {
        parts.push(format!("host={host}"));
    }
    if !label.is_empty() {
        parts.push(format!("key={label}"));
    }
    parts.push(format!("order={tier}"));
    info["route_key"] = parts.join(" / ").into();
    (info[ORDER], info["order"]) = orders(model)?;
    info[MODE] = default(text(&model["order_mode"]), "manual").into();
    info[ENABLED] = enabled.into();
    info["upstream_url_surface"] = surface.into();
    info["upstream_protocol_mode"] = mode.into();
    if model[IMAGE] == true || model["supports_responses_image_generation_tool_present"] == true {
        info[IMAGE] = (model[IMAGE] == true).into();
    }
    if let Some(limit) = model["max_input_tokens"].as_u64().filter(|n| *n > 0) {
        info["max_input_tokens"] = limit.into();
    }
    let cap = concurrency(&model["max_concurrency"])?;
    if !cap.is_null() {
        info["max_concurrency"] = cap;
    }
    for field in [DESCRIPTION, REMARK] {
        if model[field].is_null() {
            continue;
        }
        let description = model[field].as_str().ok_or(INVALID)?;
        if description.chars().count() > 2000 {
            return Err(INVALID);
        }
        if !description.trim().is_empty() {
            info[field] = description.into();
        }
    }
    entry["model_name"] = public.into();
    entry["litellm_params"] = params;
    entry["model_info"] = info;
    Ok((active, entry))
}

fn restate(main: &mut Value, active: &[Value]) -> Result<()> {
    let served: HashSet<_> = active.iter().map(|r| text(&r["model_name"])).collect();
    let current: HashMap<_, _> = active
        .iter()
        .map(|r| (text(&r["model_info"]["id"]), text(&r["model_name"])))
        .collect();
    let mut renamed = HashMap::new();
    for row in list(&main["model_list"]) {
        let name = text(&row["model_name"]);
        if served.contains(name) {
            continue;
        }
        let next = current.get(text(&row["model_info"]["id"])).copied();
        let target = renamed.entry(name.to_owned()).or_insert(next);
        if *target != next {
            *target = None;
        }
    }
    restate_groups(main, active, &renamed)
}

pub(crate) fn restate_groups(
    main: &mut Value,
    active: &[Value],
    renamed: &HashMap<String, Option<&str>>,
) -> Result<()> {
    let served: HashSet<_> = active.iter().map(|r| text(&r["model_name"])).collect();
    let mut groups = Vec::new();
    for name in list(&main["litellm_settings"]["public_model_groups"])
        .iter()
        .map(text)
        .chain(active.iter().map(|r| text(&r["model_name"])))
    {
        if served.contains(name) && !groups.contains(&name) {
            groups.push(name);
        }
    }
    if !main["litellm_settings"].is_null() && !main["litellm_settings"].is_object() {
        return Err(INVALID);
    }
    main["litellm_settings"]["public_model_groups"] = json!(groups);
    let resolve = |name: &str| {
        if name == "*" || served.contains(name) {
            Some(name.to_owned())
        } else {
            renamed.get(name).copied().flatten().map(str::to_owned)
        }
    };
    let Some(router) = main.get_mut("router_settings") else {
        return Ok(());
    };
    if let Some(aliases) = router
        .get_mut("model_group_alias")
        .and_then(Value::as_object_mut)
    {
        for (key, mut target) in std::mem::take(aliases) {
            let field = if target.is_object() {
                &mut target["model"]
            } else {
                &mut target
            };
            if let Some(name) = resolve(text(field)) {
                *field = name.into();
                aliases.insert(resolve(&key).unwrap_or(key), target);
            }
        }
    }
    for table in [
        "fallbacks",
        "context_window_fallbacks",
        "content_policy_fallbacks",
    ] {
        let Some(rows) = router.get_mut(table).and_then(Value::as_array_mut) else {
            continue;
        };
        for row in std::mem::take(rows) {
            let Value::Object(map) = row else {
                rows.push(row);
                continue;
            };
            let mut entry = json!({});
            for (from, targets) in map {
                let Some(from) = resolve(&from) else {
                    continue;
                };
                let targets = targets
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(std::slice::from_ref(&targets));
                let items = rows
                    .iter_mut()
                    .find(|r| r.get(&from).is_some())
                    .unwrap_or(&mut entry);
                for to in targets.iter().filter_map(|v| resolve(text(v))) {
                    if items[&from].is_null() {
                        items[&from] = json!([]);
                    }
                    let items = items[&from].as_array_mut().ok_or(INVALID)?;
                    if !items.iter().any(|v| v == &to) {
                        items.push(to.into());
                    }
                }
            }
            if entry != json!({}) {
                rows.push(entry);
            }
        }
    }
    Ok(())
}

pub(crate) fn import(pair: Pair, providers: &Value) -> Result<Pair> {
    let (mut main, mut side) = documents(&pair)?;
    if editor(&main, &side)? == *providers {
        return Ok(pair);
    }
    let providers = providers.as_array().ok_or(INVALID)?;
    let mut tiers: HashMap<&str, Vec<f64>> = HashMap::new();
    for p in providers {
        for model in p["models"].as_array().ok_or(INVALID)? {
            let order = orders(model)?.1.as_f64().ok_or(INVALID)?;
            tiers
                .entry(text(&model["model_name"]))
                .or_default()
                .push(order);
        }
    }
    for values in tiers.values_mut() {
        values.sort_by(f64::total_cmp);
        values.dedup();
    }
    let mut updated = json!({});
    let mut active = vec![];
    let mut inactive = vec![];
    let mut ids = HashSet::new();
    let mut key_ids = HashSet::new();
    for p in providers {
        let name = text(&p["name"]);
        if name.is_empty() || updated.get(name).is_some() {
            return Err(INVALID);
        }
        let (raw, keys) = write_provider(p, &mut key_ids)?;
        updated[name] = raw;
        for model in list(&p["models"]) {
            let order = orders(model)?.1.as_f64().ok_or(INVALID)?;
            let tier = tiers[text(&model["model_name"])]
                .iter()
                .position(|v| *v == order)
                .ok_or(INVALID)?;
            let (enabled, entry) = write_model(p, &keys, model, &mut ids, tier)?;
            if enabled {
                active.push(entry);
            } else {
                inactive.push(entry);
            }
        }
    }
    restate(&mut main, &active)?;
    main["providers"] = updated;
    main["model_list"] = active.into();
    let disabled = if inactive.is_empty() && side.as_object().ok_or(INVALID)?.len() == 1 {
        None
    } else {
        side[SIDE] = inactive.into();
        Some(serde_yaml::to_string(&side).map_err(|_| INVALID)?)
    };
    Ok(Pair {
        config: serde_yaml::to_string(&main).map_err(|_| INVALID)?,
        disabled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const SAMPLE: &str = include_str!("../../config.example.yaml");
    fn pair() -> Pair {
        Pair {
            config: SAMPLE.into(),
            disabled: None,
        }
    }

    #[test]
    fn editor_order_and_unmodified_source() {
        let mut draft = export(&pair()).unwrap();
        let model = &draft[0]["models"][0];
        assert_eq!(
            model["provider_key_id"],
            "provider-slot-bd07763e81ce456fe928af855f6105f7"
        );
        assert_eq!(model["api_base"], "");
        assert_eq!(model["manual_order"], "1");
        assert_eq!(model["effective_order"], 1);
        assert_eq!(
            model["supports_responses_image_generation_tool_present"],
            true
        );
        assert_eq!(import(pair(), &draft).unwrap().config, SAMPLE);
        draft[0]["models"][0]["description"] = "route edit".into();
        draft[0]["models"][0]["remark"] = "internal route".into();
        let next = import(pair(), &draft).unwrap();
        let doc = crate::config::Config::parse(&next.config).unwrap().doc;
        let entry = &doc["model_list"][0];
        assert_eq!(entry["model_info"][DESCRIPTION], "route edit");
        assert_eq!(entry["model_info"][REMARK], "internal route");
        assert_eq!(entry["model_info"]["order"], 1);
        assert_eq!(entry["litellm_params"]["order"], 0);
        assert_eq!(
            entry["model_info"]["route_key"],
            "model=default-chat / provider=default / upstream=openai/chat-model / host=api.example.test / key=default / order=0"
        );
    }

    #[test]
    fn rename_restates_matching_aliases_and_fallbacks_only() {
        let mut pair = pair();
        pair.config.push_str("\n  model_group_alias: {visible: {model: default-chat, hidden: false}, stale: Default-Chat}\n  fallbacks: [{'*': [default-chat, missing]}]\n");
        let mut draft = export(&pair).unwrap();
        draft[0]["models"][0]["model_name"] = "Renamed".into();
        let next = import(pair, &draft).unwrap();
        let (main, _) = documents(&next).unwrap();
        assert_eq!(
            main["litellm_settings"]["public_model_groups"],
            json!(["Renamed"])
        );
        assert_eq!(
            main["router_settings"]["model_group_alias"],
            json!({"visible":{"model":"Renamed", "hidden":false}})
        );
        assert_eq!(
            main["router_settings"]["fallbacks"],
            json!([{"*":["Renamed"]}])
        );
    }

    #[test]
    fn sidecar_preserves_switches_and_explicit_bindings() {
        let pair=Pair {config:r#"
providers:
  Relay:
    enabled: false
    api_base: https://example.test/v1
    api_keys: [{name: first, value: same}, {name: second, value: same}]
    x-young-router-relay-keys:
      version: 1
      slots:
        - {id: second-id, api_key_name: second, source: {kind: relay, station_id: s, account_id: a, resource_id: r}}
    other: [one, two]
model_list: []
general_settings: {master_key: example}
"#.into(), disabled:Some(r#"
extra_side: true
disabled_model_list:
  - model_name: Public
    litellm_params: {model: openai/gpt-test, api_key: same, ssl_verify: false, timeout: 3}
    model_info: {id: aa123456, provider: Relay, x-young-router-model-enabled: true, x-young-router-provider-key-id: second-id, max_concurrency: 0, custom: yes_please}
    entry_tag: sample
  - model_name: Public
    litellm_params: {model: openai/gpt-test, api_key: same}
    model_info: {id: bb123456, provider: Relay, x-young-router-key-binding: unbound}
"#.into())};
        let mut draft = export(&pair).unwrap();
        let models = &draft[0]["models"];
        assert_eq!(models[0]["enabled"], true);
        assert_eq!(models[0]["api_key_name"], "second");
        assert_eq!(models[0]["max_concurrency"], 0);
        assert_eq!(models[0]["ssl_verify"], "false");
        assert_eq!(models[1]["provider_key_id"], "");
        assert_eq!(models[1]["model_enabled"], false);
        draft[0]["enabled"] = true.into();
        draft[0]["api_keys"][1]["value"] = "rotated".into();
        let next = import(pair, &draft).unwrap();
        crate::core::validate_disabled(next.disabled.as_deref()).unwrap();
        let (main, side) = documents(&next).unwrap();
        assert_eq!(main["providers"]["Relay"]["other"], json!(["one", "two"]));
        assert!(main.get("router_settings").is_none());
        assert_eq!(side["extra_side"], true);
        assert_eq!(side[SIDE][0]["model_info"][BINDING], "unbound");
        let row = &main["model_list"][0];
        assert_eq!(row["entry_tag"], "sample");
        assert_eq!(row["litellm_params"]["api_key"], "rotated");
        assert_eq!(row["litellm_params"]["timeout"], 3);
        assert_eq!(row["litellm_params"]["ssl_verify"], false);
        assert_eq!(row["model_info"]["custom"], "yes_please");
        assert_eq!(row["model_info"]["max_concurrency"], 0);
        let roundtrip = export(&next).unwrap();
        assert_eq!(roundtrip[0]["api_keys"][1]["source"]["resource_id"], "r");
        assert_eq!(roundtrip[0]["models"][1]["provider_key_id"], "");
    }

    #[test]
    fn adapter_canonicalization_matches_original_route_identity_rules() {
        for (upstream, wire, login, expected) in [
            ("plain", "openai/chat", false, "openai/plain"),
            (
                "openai/vendor/model",
                "openai/chat",
                false,
                "openai/vendor/model",
            ),
            ("anthropic/claude", "anthropic", false, "anthropic/claude"),
            ("chatgpt/gpt-5", "openai/responses", false, "openai/gpt-5"),
            ("azure/gpt-4o", "openai/chat", false, "azure/gpt-4o"),
            ("openrouter/free", "openai/chat", false, "openrouter/free"),
            (
                "openrouter/openai/gpt-5.6-sol",
                "openai/chat",
                false,
                "openrouter/openai/gpt-5.6-sol",
            ),
            (
                "together_ai/meta-llama/Llama-3",
                "openai/chat",
                false,
                "together_ai/meta-llama/Llama-3",
            ),
            (
                "meta-llama/Llama-3-70b",
                "openai/chat",
                false,
                "openai/meta-llama/Llama-3-70b",
            ),
            (
                "responses/example",
                "openai/responses",
                false,
                "openai/responses/example",
            ),
            ("gpt-5.4", "openai/responses", true, "chatgpt/gpt-5.4"),
            (
                "openai/gpt-5.4",
                "openai/responses",
                true,
                "chatgpt/gpt-5.4",
            ),
            ("azure/gpt-4o", "openai/responses", true, "azure/gpt-4o"),
        ] {
            assert_eq!(
                adapter(upstream, wire, login).unwrap(),
                expected,
                "{upstream} / {wire} / login={login}"
            );
        }
        assert!(adapter("openai/   ", "openai/chat", false).is_err());
    }

    #[test]
    fn route_adapter_base_and_capability_flag_round_trip_without_rewriting_identity() {
        let pair = Pair {
            config: r#"
providers:
  alpha:
    api_base: "https://alpha.test/v1"
    api_keys:
      - name: default
        value: "sk-alpha"
  beta:
    api_base: "https://beta.test/v1"
    api_keys:
      - name: default
        value: "sk-beta"
model_list:
  - model_name: overridden
    litellm_params:
      model: openai/vendor-a
      api_base: "https://override.test/v1"
      api_key: "sk-alpha"
    model_info:
      id: "00000001"
      provider: alpha
  - model_name: azure-route
    litellm_params:
      model: azure/gpt-4o
      api_base: "https://azure.test"
      api_key: "sk-beta"
    model_info:
      id: "00000002"
      provider: beta
  - model_name: namespaced
    litellm_params:
      model: meta-llama/Llama-3-70b
      api_base: "https://beta.test/v1"
      api_key: "sk-beta"
    model_info:
      id: "00000003"
      provider: beta
      supports_responses_image_generation_tool: "false"
  - model_name: response-adapter-name
    litellm_params:
      model: responses/example
      api_base: "https://beta.test/v1"
      api_key: "sk-beta"
    model_info:
      id: "00000004"
      provider: beta
"#
            .trim_start()
            .into(),
            disabled: None,
        };

        let mut draft = export(&pair).unwrap();
        draft[1]["models"][1]["description"] = "edited".into();
        let models: Vec<_> = draft
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|provider| provider["models"].as_array().unwrap())
            .collect();
        let draft_model = |name: &str| {
            models
                .iter()
                .find(|model| model["model_name"] == name)
                .unwrap()
        };
        assert_eq!(
            draft_model("overridden")["api_base"],
            "https://override.test/v1"
        );
        assert_eq!(draft_model("azure-route")["litellm_model"], "azure/gpt-4o");
        assert_eq!(
            draft_model("namespaced")["supports_responses_image_generation_tool"],
            false
        );

        let imported = import(pair, &draft).unwrap();
        let doc: Value = serde_yaml::from_str(&imported.config).unwrap();
        let rows = doc["model_list"].as_array().unwrap();
        let row = |name: &str| rows.iter().find(|row| row["model_name"] == name).unwrap();
        assert_eq!(
            row("overridden")["litellm_params"]["api_base"],
            "https://override.test/v1"
        );
        assert_eq!(
            row("azure-route")["litellm_params"]["model"],
            "azure/gpt-4o"
        );
        assert_eq!(
            row("namespaced")["litellm_params"]["model"],
            "openai/meta-llama/Llama-3-70b"
        );
        assert_eq!(
            row("namespaced")["model_info"]["supports_responses_image_generation_tool"],
            false
        );
        assert_eq!(
            row("response-adapter-name")["litellm_params"]["model"],
            "openai/responses/example"
        );

        let second_pair = Pair {
            config: imported.config,
            disabled: imported.disabled,
        };
        let expected = second_pair.config.clone();
        let second_draft = export(&second_pair).unwrap();
        let second = import(second_pair, &second_draft).unwrap();
        assert_eq!(second.config, expected);
    }
}
