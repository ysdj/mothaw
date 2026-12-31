use super::*;
use crate::{config::text, core::Failure};
use std::time::Duration;

const INVALID: Failure = (
    "invalid_secret",
    "The requested secret field is unavailable",
);
const VALUE_INVALID: Failure = ("invalid_secret", "The secret value is invalid");
const SECRET_TTL: Duration = Duration::from_secs(600);
const READ_TTL: Duration = Duration::from_secs(30);
const MAX_CAPABILITIES: usize = 32;

pub(super) struct Lease {
    pub(super) owner: String,
    domain: String,
    field: String,
    target: Option<String>,
    revision: u64,
    expires: Instant,
}

pub(super) struct ReadLease {
    pub(super) owner: String,
    domain: String,
    field: String,
    target: Option<String>,
    expires: Instant,
}

struct Descriptor {
    domain: String,
    field: String,
    target: Option<String>,
    present: bool,
    value: Option<String>,
}

fn canonical_domain(value: &str) -> Option<&'static str> {
    Some(match value {
        "providers-models" | "providers_models" => "providers_models",
        "codex-settings" | "codex_settings" | "codex" => "codex",
        "claude-settings" | "claude_settings" | "claude" => "claude",
        "antigravity-settings" | "antigravity_settings" | "antigravity" => "antigravity",
        "runtime-settings" | "runtime_settings" | "runtime" => "runtime",
        "webdav-settings" | "webdav_settings" | "webdav" => "webdav",
        "relay-accounts" | "relay_accounts" => "relay_accounts",
        "language" => "language",
        "logs" => "logs",
        "clients" => "clients",
        _ => return None,
    })
}

fn target(value: &Value, required: bool) -> Result<Option<String>, Failure> {
    match value {
        Value::Null => (!required).then_some(None).ok_or(INVALID),
        Value::String(value) if value.is_empty() && !required => Ok(None),
        Value::String(value)
            if !value.is_empty() && value.len() <= 256 && !value.contains(['\0', '\r', '\n']) =>
        {
            Ok(Some(value.clone()))
        }
        _ => Err(INVALID),
    }
}

fn locate(doc: &Value, target: &str) -> Result<(String, String, bool, String), Failure> {
    let pieces: Vec<_> = target.split('\x1f').collect();
    let provider = *pieces.first().filter(|p| !p.is_empty()).ok_or(INVALID)?;
    let p = doc["providers"]
        .get(provider)
        .filter(|v| v.is_object())
        .ok_or(INVALID)?;
    if p["x-young-router-provider-auth"]["kind"]
        .as_str()
        .is_some_and(|k| k != "api_key")
    {
        return Err(INVALID);
    }
    let slots = p["x-young-router-relay-keys"]["slots"].as_array();
    let keys = p["api_keys"].as_array();
    let name = match pieces.as_slice() {
        [_] => keys
            .and_then(|v| v.first())
            .map_or_else(|| "default".to_owned(), |k| text(&k["name"]).to_owned()),
        [_, name] if !name.is_empty() => (*name).to_owned(),
        [_, "id", id] if !id.is_empty() => slots
            .and_then(|v| v.iter().find(|s| s["id"] == *id))
            .map(|s| text(&s["api_key_name"]).to_owned())
            .or_else(|| {
                crate::providers::provider_key_records(provider, p)
                    .into_iter()
                    .find(|key| key.id == *id)
                    .map(|key| key.name)
            })
            .ok_or(INVALID)?,
        _ => return Err(INVALID),
    };
    let entry = keys.and_then(|v| v.iter().find(|k| k["name"] == name));
    if name.is_empty()
        || pieces.len() > 1
            && entry.is_none()
            && !slots.is_some_and(|ss| ss.iter().any(|s| s["api_key_name"] == name))
        || slots.is_some_and(|ss| {
            ss.iter()
                .any(|s| s["api_key_name"] == name && s["source"]["kind"] == "relay")
        })
    {
        return Err(INVALID);
    }
    let value = entry
        .map(|key| text(&key["value"]).to_owned())
        .unwrap_or_default();
    Ok((provider.into(), name, !value.is_empty(), value))
}

fn provider_secret(
    core: &crate::core::Core,
    session: &str,
    target: &str,
) -> Result<(bool, String), Failure> {
    if let Some((token, key_name)) = crate::core::Core::pending_secret_target(target)? {
        let value = core
            .pending_provider_credential(session, &token, key_name.as_deref())?
            .unwrap_or_default();
        return Ok((!value.trim().is_empty(), value));
    }
    let document = core.projected()?;
    if let [provider, "id", id] = target.split('\x1f').collect::<Vec<_>>().as_slice()
        && let Some(record) =
            crate::providers::provider_key_records(provider, &document["providers"][*provider])
                .into_iter()
                .find(|record| record.id == *id && record.source["kind"] == "relay")
    {
        return Ok((!record.value.is_empty(), record.value));
    }
    let (_, _, present, value) = locate(&document, target)?;
    Ok((present, value))
}

fn descriptor(
    app: &Shared,
    core: &crate::core::Core,
    session: &str,
    domain: &str,
    field: &str,
    target: Option<String>,
    read: bool,
) -> Result<Descriptor, Failure> {
    let domain = domain.to_owned();
    let field = field.trim().to_owned();
    match (domain.as_str(), field.as_str()) {
        ("codex" | "claude", "direct_api_key") => {
            let target = target.ok_or(INVALID)?;
            if read {
                let value = core.direct_api_key_value(app, &domain)?;
                Ok(Descriptor {
                    domain,
                    field,
                    target: Some(target),
                    present: !value.trim().is_empty(),
                    value: Some(value),
                })
            } else {
                let present = core.direct_api_key_staged(&domain, &target);
                Ok(Descriptor {
                    domain,
                    field,
                    target: Some(target),
                    present,
                    value: None,
                })
            }
        }
        ("providers_models", "api_key") => {
            let target = target.ok_or(INVALID)?;
            let (present, value) = provider_secret(core, session, &target)?;
            Ok(Descriptor {
                domain,
                field,
                target: Some(target),
                present,
                value: read.then_some(value),
            })
        }
        ("relay_accounts", "api_key" | "password" | "session") => {
            let target = target.ok_or(INVALID)?;
            let (present, value) = core
                .relay
                .credential(&app.file, &field, &target, read)
                .map_err(|_| INVALID)?;
            Ok(Descriptor {
                domain,
                field,
                target: Some(target),
                present,
                value,
            })
        }
        ("webdav", "password") if !read => {
            if target.is_some() {
                return Err(INVALID);
            }
            let present = crate::webdav::snapshot(
                &app.runtime,
                &app.file,
                core.rev,
                core.webdav_draft().as_ref(),
            )
            .map_err(|_| INVALID)?["password_configured"]
                == true;
            Ok(Descriptor {
                domain,
                field,
                target: None,
                present,
                value: None,
            })
        }
        ("runtime", "setting") => {
            let target = target.ok_or(INVALID)?;
            if !matches!(
                target.as_str(),
                crate::runtime::MASTER_KEY
                    | crate::runtime::WEB_PASSWORD
                    | crate::runtime::VISION_CONFIG
            ) {
                return Err(INVALID);
            }
            let value = read
                .then(|| core.runtime_secret_value(app, &target))
                .transpose()?;
            let present = match &value {
                Some(value) => !value.trim().is_empty(),
                None => core.runtime_secret_present(app, &target)?,
            };
            Ok(Descriptor {
                domain,
                field,
                target: Some(target),
                present,
                value,
            })
        }
        _ => Err(INVALID),
    }
}

fn capability_request(p: &Value, read: bool) -> Result<(String, String, Option<String>), Failure> {
    let object = p.as_object().ok_or(INVALID)?;
    let allowed: &[&str] = if read {
        &["domain", "field", "target"]
    } else {
        &["domain", "field", "target", "purpose"]
    };
    if object.keys().any(|key| !allowed.contains(&key.as_str()))
        || !object.contains_key("domain")
        || !object.contains_key("field")
        || read && !object.contains_key("target")
    {
        return Err(INVALID);
    }
    if !read
        && object
            .get("purpose")
            .is_some_and(|purpose| purpose != "settings")
    {
        return Err(INVALID);
    }
    let domain = canonical_domain(object["domain"].as_str().ok_or(INVALID)?).ok_or(INVALID)?;
    let field = object["field"].as_str().ok_or(INVALID)?;
    let required = match (domain, field.trim()) {
        ("providers_models", "api_key")
        | ("relay_accounts", "api_key" | "password" | "session")
        | ("runtime", "setting")
        | ("codex" | "claude", "direct_api_key") => true,
        ("webdav", "password") if !read => false,
        _ => return Err(INVALID),
    };
    let target = target(object.get("target").unwrap_or(&Value::Null), required)?;
    Ok((domain.to_owned(), field.to_owned(), target))
}

fn field_token(p: &Value, name: &str) -> Result<String, Failure> {
    p[name]
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .map(str::to_owned)
        .ok_or(INVALID)
}

fn value_valid(lease: &Lease, value: &str) -> bool {
    let limit = if lease.domain == "runtime"
        && lease.field == "setting"
        && lease.target.as_deref() == Some(crate::runtime::VISION_CONFIG)
    {
        256 * 1024
    } else {
        16 * 1024
    };
    let multiline = lease.domain == "runtime"
        && lease.field == "setting"
        && lease.target.as_deref() == Some(crate::runtime::VISION_CONFIG);
    value.len() <= limit && !value.contains('\0') && (multiline || !value.contains(['\r', '\n']))
}

fn write_provider_key(
    app: &Shared,
    core: &mut crate::core::Core,
    session: &str,
    target: &str,
    value: &str,
    save: bool,
) -> Result<bool, Failure> {
    if let Some((token, key_name)) = crate::core::Core::pending_secret_target(target)? {
        if save {
            return Err(INVALID);
        }
        return core.stage_pending_provider_key(app, session, &token, key_name.as_deref(), value);
    }
    let value = value.trim();
    let mut doc = if save {
        core.committed_providers()?
    } else {
        core.projected()?
    };
    let (provider, name, _, _) = locate(&doc, target)?;
    let p = &mut doc["providers"][&provider];
    if p["api_keys"].is_null() {
        p["api_keys"] = json!([])
    }
    let keys = p["api_keys"].as_array_mut().ok_or(INVALID)?;
    let first = keys.first().is_none_or(|k| k["name"] == name);
    let old = keys
        .iter()
        .find(|k| k["name"] == name)
        .map(|k| k["value"].clone());
    if value.is_empty() {
        keys.retain(|k| k["name"] != name);
    } else if let Some(entry) = keys.iter_mut().find(|k| k["name"] == name) {
        entry["value"] = value.into()
    } else {
        keys.push(json!({"name":name,"value":value}));
    }
    if p["x-young-router-relay-keys"].is_null() {
        p["x-young-router-relay-keys"] = json!({"version":1,"slots":[]})
    }
    let slots = p["x-young-router-relay-keys"]["slots"]
        .as_array_mut()
        .ok_or(INVALID)?;
    let slot = if let Some(s) = slots.iter().find(|s| s["api_key_name"] == name) {
        s["id"].clone()
    } else {
        let id = uuid::Uuid::new_v4().simple().to_string();
        slots.push(json!({"api_key_name":name,"source":{"kind":"independent"},"id":id}));
        id.into()
    };
    let provider_active = p["enabled"] != false;
    for row in doc["model_list"].as_array_mut().ok_or(INVALID)? {
        if row["model_info"]["provider"] != provider {
            continue;
        }
        let info = &mut row["model_info"];
        let bound = match info["x-young-router-provider-key-id"]
            .as_str()
            .filter(|v| !v.is_empty())
        {
            Some(id) => slot == id,
            None => info["api_key_name"] == name,
        };
        let unbound =
            info["api_key_name"].is_null() && info["x-young-router-provider-key-id"].is_null();
        if bound
            && value.is_empty()
            && provider_active
            && info["x-young-router-model-enabled"] != false
            && row["enabled"] != false
        {
            return Err((
                "invalid_secret",
                "An enabled model is using this provider key",
            ));
        }
        if bound
            || unbound
                && (old.as_ref() == Some(&row["litellm_params"]["api_key"])
                    || first && text(&row["litellm_params"]["api_key"]).is_empty())
        {
            row["litellm_params"]["api_key"] = value.into();
        }
    }
    // Keep empty slots addressable, including when a native dialog clears a key.
    crate::providers::rebuild_route_keys(&mut doc);
    if save {
        core.save_providers(app, doc)?;
    } else {
        core.stage_projected(doc).map_err(|_| INVALID)?;
    }
    app.activity.publish(core.rev, "provider.secret");
    Ok(!value.is_empty())
}

fn remove_oldest<T>(
    leases: &mut HashMap<String, T>,
    owner: &str,
    get_owner: impl Fn(&T) -> &str,
    get_expiry: impl Fn(&T) -> Instant,
) {
    if leases
        .values()
        .filter(|lease| get_owner(lease) == owner)
        .count()
        < MAX_CAPABILITIES
    {
        return;
    }
    if let Some(old) = leases
        .iter()
        .filter(|(_, lease)| get_owner(lease) == owner)
        .min_by_key(|(_, lease)| get_expiry(lease))
        .map(|(key, _)| key.clone())
    {
        leases.remove(&old);
    }
}

fn operate(app: &Shared, session: &str, op: &str, p: &Value) -> Result<Value, Failure> {
    let owner = key(session);
    if matches!(op, "capability" | "read-capability") {
        let read = op == "read-capability";
        let (domain, field, target) = capability_request(p, read)?;
        let core = app.core.lock().map_err(|_| INVALID)?;
        let descriptor = descriptor(app, &core, session, &domain, &field, target, read)?;
        let mut sessions = app.admin.sessions.lock().map_err(|_| INVALID)?;
        let now = Instant::now();
        sessions.secrets.retain(|_, lease| lease.expires > now);
        sessions.secret_reads.retain(|_, lease| lease.expires > now);
        let issued = crate::config::token();
        let present = if read {
            descriptor
                .value
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
        } else {
            descriptor.present
        };
        if read {
            remove_oldest(
                &mut sessions.secret_reads,
                &owner,
                |lease| &lease.owner,
                |lease| lease.expires,
            );
            sessions.secret_reads.insert(
                key(&issued),
                ReadLease {
                    owner,
                    domain: descriptor.domain.clone(),
                    field: descriptor.field.clone(),
                    target: descriptor.target.clone(),
                    expires: now + READ_TTL,
                },
            );
            return Ok(json!({
                "protocol_version": 1,
                "secret_read_token": issued,
                "revision": core.rev,
                "present": present,
            }));
        }
        remove_oldest(
            &mut sessions.secrets,
            &owner,
            |lease| &lease.owner,
            |lease| lease.expires,
        );
        sessions.secrets.insert(
            key(&issued),
            Lease {
                owner,
                domain: descriptor.domain,
                field: descriptor.field,
                target: descriptor.target,
                revision: core.rev,
                expires: now + SECRET_TTL,
            },
        );
        return Ok(json!({
            "protocol_version": 1,
            "secret_token": issued,
            "revision": core.rev,
            "present": present,
        }));
    }

    let mut core = app.core.lock().map_err(|_| INVALID)?;
    if op == "read" {
        if p.as_object()
            .is_none_or(|object| object.len() != 1 || !object.contains_key("secret_read_token"))
        {
            return Err(INVALID);
        }
        let issued = field_token(p, "secret_read_token")?;
        let lease = {
            let mut sessions = app.admin.sessions.lock().map_err(|_| INVALID)?;
            let lease_key = key(&issued);
            let lease = sessions.secret_reads.get(&lease_key).ok_or(INVALID)?;
            if lease.owner != owner {
                return Err(INVALID);
            }
            if lease.expires <= Instant::now() {
                sessions.secret_reads.remove(&lease_key);
                return Err(INVALID);
            }
            let lease = sessions.secret_reads.remove(&lease_key).ok_or(INVALID)?;
            lease
        };
        let value = if lease.domain == "providers_models" && lease.field == "api_key" {
            provider_secret(&core, session, lease.target.as_deref().ok_or(INVALID)?)?.1
        } else if lease.domain == "relay_accounts"
            && matches!(lease.field.as_str(), "api_key" | "password" | "session")
        {
            core.relay
                .credential(
                    &app.file,
                    &lease.field,
                    lease.target.as_deref().ok_or(INVALID)?,
                    true,
                )
                .map_err(|_| INVALID)?
                .1
                .ok_or(INVALID)?
        } else if lease.domain == "runtime" && lease.field == "setting" {
            core.runtime_secret_value(app, lease.target.as_deref().ok_or(INVALID)?)?
        } else if matches!(lease.domain.as_str(), "codex" | "claude")
            && lease.field == "direct_api_key"
        {
            core.direct_api_key_value(app, &lease.domain)?
        } else {
            return Err(INVALID);
        };
        return Ok(json!({"protocol_version":1,"value":value}));
    }

    if !matches!(op, "stage" | "save") {
        return Err(INVALID);
    }
    let (issued, value) = {
        let object = p.as_object().ok_or(INVALID)?;
        if object.len() != 2 || !object.contains_key("secret_token") {
            return Err(INVALID);
        }
        let issued = field_token(p, "secret_token")?;
        let value = if object.contains_key("value") {
            p["value"].as_str().ok_or(VALUE_INVALID)?.to_owned()
        } else if p["clear"] == true {
            String::new()
        } else {
            return Err(INVALID);
        };
        (issued, value)
    };
    let lease = {
        let mut sessions = app.admin.sessions.lock().map_err(|_| INVALID)?;
        let lease_key = key(&issued);
        let lease = sessions.secrets.get(&lease_key).ok_or(INVALID)?;
        if lease.owner != owner {
            return Err(INVALID);
        }
        if lease.expires <= Instant::now() {
            sessions.secrets.remove(&lease_key);
            return Err(INVALID);
        }
        sessions.secrets.remove(&lease_key).ok_or(INVALID)?
    };
    if core.rev != lease.revision {
        return Err((
            "revision_conflict",
            "Configuration changed; request a new secret capability",
        ));
    }
    if op == "save" && (lease.domain != "providers_models" || lease.field != "api_key") {
        return Err(INVALID);
    }
    if !value_valid(&lease, &value) {
        return Err(VALUE_INVALID);
    }
    let present = match (lease.domain.as_str(), lease.field.as_str()) {
        ("webdav", "password") => {
            core.stage_webdav_password(app, &value)?;
            !value.is_empty()
        }
        ("providers_models", "api_key") => write_provider_key(
            app,
            &mut core,
            session,
            lease.target.as_deref().ok_or(INVALID)?,
            &value,
            op == "save",
        )?,
        ("runtime", "setting") => {
            core.stage_runtime_secret(app, lease.target.as_deref().ok_or(INVALID)?, &value)?
        }
        ("codex" | "claude", "direct_api_key") => core.stage_direct_api_key(
            &lease.domain,
            lease.target.as_deref().ok_or(INVALID)?,
            &value,
        ),
        _ => return Err(INVALID),
    };
    Ok(json!({
        "protocol_version": 1,
        "revision": core.rev,
        "present": present,
    }))
}

fn host_failure(status: StatusCode, code: &str, message: &str, retryable: bool) -> Response {
    (
        status,
        Json(json!({
            "protocol_version": 1,
            "request_id": "invalid",
            "ok": false,
            "error": {"code": code, "message": message, "retryable": retryable},
        })),
    )
        .into_response()
}

pub async fn handle(
    State(app): State<Shared>,
    axum::extract::Path(op): axum::extract::Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !matches!(
        op.as_str(),
        "capability" | "stage" | "save" | "read-capability" | "read"
    ) {
        return host_failure(
            StatusCode::NOT_FOUND,
            "not_found",
            "Core IPC route is unavailable",
            false,
        );
    }
    let Some(session) = app.admin.auth(&headers) else {
        return host_failure(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Core IPC authentication failed",
            false,
        );
    };
    let _guard = if matches!(op.as_str(), "stage" | "save") {
        Some(app.relay_edits.lock().await)
    } else {
        None
    };
    let p = match super::message::decode_object(&body) {
        Ok(p) => p,
        Err(error) => {
            return host_failure(StatusCode::BAD_REQUEST, error.code, error.message, false);
        }
    };
    let worker = app.clone();
    let session = session.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        if worker.admin.auth(&headers) != Some(session.as_str()) {
            return None;
        }
        Some(operate(&worker, &session, &op, &p))
    })
    .await;
    let result = match result {
        Ok(Some(result)) => result,
        Ok(None) => {
            return host_failure(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Core IPC authentication failed",
                false,
            );
        }
        Err(_) => {
            return host_failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "core_error",
                "Core unavailable",
                true,
            );
        }
    };
    match result {
        Ok(value) => Json(value).into_response(),
        Err((code, message)) => host_failure(
            StatusCode::BAD_REQUEST,
            code,
            message,
            code == "revision_conflict",
        ),
    }
}
