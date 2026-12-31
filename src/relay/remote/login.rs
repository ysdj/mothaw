use super::*;

const LOGIN: Failure = ("relay_login_failed", "Relay login result is invalid");
const RESTORE: Failure = (
    "relay_restore_failed",
    "Relay session could not be restored",
);
const DENIED: Failure = ("relay_login_rejected", "Relay login was rejected");
const EMAIL_REQUIRED: Failure = (
    "relay_login_email_required",
    "Relay login requires the account's email address",
);
pub(super) const LIMIT: Failure = (
    "relay_session_limit",
    "Relay login was refused: the station's concurrent-session limit is reached",
);

pub(super) struct Captured {
    password: String,
    issued: Value,
    expires: std::time::Instant,
}

fn string(v: &Value, limit: usize) -> Result<&str, Failure> {
    if v.is_null() {
        return Ok("");
    }
    v.as_str()
        .filter(|s| s.len() <= limit && !s.contains(char::is_control))
        .ok_or(LOGIN)
}

fn refusal_names_email_field(status: u16, body: &[u8]) -> bool {
    if status != 400 {
        return false;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(|payload| !session_limit_refusal(payload))
        .and_then(|payload| payload["message"].as_str().map(str::to_owned))
        .is_some_and(|message| {
            let message = message.to_lowercase();
            message.contains("email") && (message.contains("validation") || message.contains("tag"))
        })
}

pub(super) async fn automatic_login(
    app: &Shared,
    id: &str,
    base: &str,
    kind: &str,
    username: &str,
    password: &str,
) -> Result<Value, Failure> {
    let result = password_login(&app.relay_http, &app.client, base, kind, username, password).await;
    if matches!(result, Err(DENIED | EMAIL_REQUIRED)) {
        app.relay_sessions
            .refused
            .lock()
            .unwrap()
            .insert(id.to_owned(), std::time::Instant::now());
    } else if result.is_ok() {
        app.relay_sessions.clear_refusal(id);
    }
    result
}

pub(super) async fn password_login(
    http: &RelayHttp,
    client: &Client,
    base: &str,
    kind: &str,
    username: &str,
    password: &str,
) -> Result<Value, Failure> {
    let (path, body) = if kind == "newapi" {
        (
            "/api/user/login",
            json!({"username":username,"password":password}),
        )
    } else {
        (
            "/api/v1/auth/login",
            json!({"email":username,"password":password}),
        )
    };
    let reply = http
        .request(
            client,
            base,
            Method::POST,
            path,
            HeaderMap::new(),
            Some(body),
        )
        .await
        .map_err(|error| match error {
            RATE_LIMITED => RATE_LIMITED,
            INVALID_RESPONSE => DENIED,
            _ => ("relay_unreachable", "Relay is unavailable"),
        })?;
    let jar = cookies(&reply.headers, BTreeMap::new());
    if refusal_names_email_field(reply.status, &reply.body) {
        return Err(EMAIL_REQUIRED);
    }
    let answer = decode(reply).map_err(|e| if e == LIMIT { e } else { DENIED })?;
    if answer["require_2fa"] == true || answer["requires_2fa"] == true {
        return Err(DENIED);
    }
    let access = string(&answer["access_token"], 32768)?.trim();
    if jar.is_empty() && access.is_empty() {
        return Err(DENIED);
    }
    let verified = [
        &answer["user"]["username"],
        &answer["user"]["email"],
        &answer["username"],
    ]
    .into_iter()
    .map(text)
    .find(|s| !s.is_empty())
    .unwrap_or(username);
    Ok(
        json!({"username":verified,"user_id":answer["user"].get("id").unwrap_or(&answer["id"]),"cookie":jar,"access_token":access,"refresh_token":string(&answer["refresh_token"],32768)?.trim()}),
    )
}

fn identity(doc: &mut Value, p: &Value, pending: bool) -> Result<usize, Failure> {
    let aid = super::super::field(&p["account_id"])?;
    let kind = text(&p["type"]);
    if !matches!(kind, "newapi" | "sub2api") {
        return Err(LOGIN);
    }
    let account_origin = super::super::persisted_origin(&p["origin"])?;
    let base_key = super::super::station_origin_key(&p["origin"])?;
    let requested_station_origin = p
        .get("station_origin")
        .map(super::super::persisted_origin)
        .transpose()?;
    let same_origin = |s: &Value| {
        super::super::station_origin_key(&s["origin"])
            .ok()
            .as_deref()
            == Some(base_key.as_str())
    };
    let matches = |s: &Value| s["type"] == kind && same_origin(s);
    if let Some(i) = rows(doc, "accounts").iter().position(|a| a["id"] == aid) {
        let a = &doc["accounts"][i];
        return (a["type"] == kind
            && rows(doc, "stations")
                .iter()
                .any(|s| s["id"] == a["station_id"] && matches(s)))
        .then_some(i)
        .ok_or(LOGIN);
    }
    if !pending || doc["version"] != 3 {
        return Err(LOGIN);
    }
    let selected = rows(doc, "stations")
        .iter()
        .find(|s| p["station_id"].is_string() && s["id"] == p["station_id"])
        .cloned();
    let st = if let Some(st) = selected {
        if !matches(&st) {
            return Err(LOGIN);
        }
        st
    } else {
        if let Some(candidate) = requested_station_origin.as_deref()
            && super::super::station_origin_key(&json!(candidate))? != base_key
        {
            return Err(LOGIN);
        }
        if let Some(st) = rows(doc, "stations").iter().find(|s| same_origin(s)) {
            if !matches(st) {
                return Err(LOGIN);
            }
            st.clone()
        } else {
            if rows(doc, "stations").len() >= 64 || p.get("station_type").is_some_and(|v| v != kind)
            {
                return Err(LOGIN);
            }
            let name = super::super::field(p.get("station_name").unwrap_or(&p["label"]))?;
            let sid = if p["station_id"].is_null() {
                super::super::id()
            } else {
                super::super::field(&p["station_id"])?.to_owned()
            };
            let station_origin = requested_station_origin.unwrap_or(account_origin);
            let st = json!({"id":sid,"name":name,"origin":station_origin,"type":kind});
            list(doc, "stations").push(st.clone());
            st
        }
    };
    if let Some(i) = rows(doc, "accounts")
        .iter()
        .position(|a| a["station_id"] == st["id"] && a["username"] == p["username"])
    {
        return Ok(i);
    }
    if rows(doc, "accounts").len() >= 64 {
        return Err(LOGIN);
    }
    super::super::field(&p["label"])?;
    let accounts = list(doc, "accounts");
    accounts.push(super::super::fresh(
        &st,
        &p["account_id"],
        &p["label"],
        &p["username"],
    ));
    Ok(accounts.len() - 1)
}

/// Restore the login a usage read just found expired.  This is the
/// `OnlineUsageReader._relogin` callback's owner: Core alone may rotate the
/// stored session, so a page read reports the refusal and this function does
/// the probe/renew/saved-password work once before the same page is read again.
pub(crate) async fn relogin_saved_password(app: &Shared, account_id: &str) -> bool {
    relogin_saved_password_inner(app, account_id)
        .await
        .unwrap_or(false)
}

async fn relogin_saved_password_inner(app: &Shared, account_id: &str) -> Result<bool, Failure> {
    let mut session_lock = app.relay_sessions.lock(account_id).await;
    if session_lock.is_some() {
        return Ok(false);
    }
    let baseline = {
        let core = app.core.lock().map_err(|_| IO)?;
        if core.relay.dirty() {
            return Ok(false);
        }
        read(&app.file)?
    };
    let Some(baseline) = baseline else {
        return Ok(false);
    };
    let mut doc = parse(Some(&baseline))?;
    let Some(index) = rows(&doc, "accounts")
        .iter()
        .position(|account| account["id"] == account_id)
    else {
        return Ok(false);
    };
    let original = doc["accounts"][index].clone();
    let station = match Station::new(app, &doc, &original) {
        Ok(station) => station,
        Err(_) => return Ok(false),
    };
    let mut used_password = false;
    let mut values = None;
    let session = match station.profile().await {
        Ok(_) => original["session"].clone(),
        Err(error) if error == REJECTED => match station.renew(&original["session"]).await {
            Ok(session) => session,
            Err(error) if error == REJECTED => {
                if original["remember_password"] != true
                    || original["auto_login_unconfirmed"] == true
                    || text(&original["username"]).is_empty()
                    || text(&original["password"]).is_empty()
                {
                    return Ok(false);
                }
                let origin_value = rows(&doc, "stations")
                    .iter()
                    .find(|station| station["id"] == original["station_id"])
                    .and_then(|station| station["origin"].as_str())
                    .unwrap_or_else(|| original["origin"].as_str().unwrap_or_default());
                if recovery::session_limited(&original, &app.settings)
                    || app.relay_sessions.waiting(account_id, &app.settings)
                {
                    return Ok(false);
                }
                let answer = automatic_login(
                    app,
                    account_id,
                    &origin(&json!(origin_value))?,
                    text(&original["type"]),
                    text(&original["username"]),
                    text(&original["password"]),
                )
                .await;
                match answer {
                    Ok(answer) => {
                        let mut session = json!({});
                        for key in ["cookie", "access_token", "refresh_token"] {
                            let value = text(&answer[key]).trim();
                            if !value.is_empty() {
                                session[key] = value.into();
                            }
                        }
                        used_password = true;
                        values = Some(answer);
                        session
                    }
                    Err(LIMIT) => {
                        save_session_limit(app, &baseline, &mut doc, index)?;
                        return Ok(false);
                    }
                    Err(_) => return Ok(false),
                }
            }
            Err(_) => return Ok(false),
        },
        Err(_) => return Ok(false),
    };
    if original["remember_session"] == false
        || session.as_object().is_none_or(|object| object.is_empty())
    {
        return Ok(false);
    }
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let issued_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let account = &mut doc["accounts"][index];
    if account["session"] != session {
        account["session_issued_at"] = issued_at.into();
    }
    account["session"] = session;
    account["login_status"] = "signed_in".into();
    account["login_observed_at"] = now.clone().into();
    account["last_updated_at"] = now.into();
    account["session_limit_at"] = "".into();
    account["auto_login_unconfirmed"] = used_password.into();
    account["resource_status"] = "idle".into();
    account["resource_error"] = "none".into();
    if let Some(answer) = values {
        let username = text(&answer["username"]).trim();
        if !username.is_empty() {
            account["username"] = username.into();
        }
        if let Some(id) = ident(&answer["user_id"]) {
            account["user_id"] = id.into();
        }
    }
    let mut core = app.core.lock().map_err(|_| IO)?;
    if core.relay.dirty() || read(&app.file)?.as_deref() != Some(baseline.as_str()) {
        return Ok(false);
    }
    save(
        &crate::relay::data_path(&app.file, "relay-accounts.json"),
        &serde_json::to_string_pretty(&crate::relay::durable_document(&doc)).map_err(|_| IO)?,
    )
    .map_err(|_| IO)?;
    core.reset_disk_domains(app, &["relay_accounts"]);
    core.rev += 1;
    app.activity.publish(core.rev, "relay.login");
    *session_lock = None;
    Ok(true)
}

async fn update_inner(
    app: &Shared,
    headers: &HeaderMap,
    op: &str,
    p: &Value,
    trusted_browser: bool,
) -> Result<(Value, String), Failure> {
    let auth = app.admin.auth(headers).ok_or(LOGIN)?;
    let native = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        == Some(auth);
    let aid = super::super::field(&p["account_id"])?;
    let allowed = match op {
        "login" => &[
            "account_id",
            "type",
            "label",
            "origin",
            "username",
            "cookie",
            "access_token",
            "refresh_token",
            "password",
            "user_id",
            "station_id",
            "station_name",
            "station_type",
            "station_origin",
            "remember_password",
            "auto_grouping",
            "pending_account",
        ][..],
        "restore" => &[
            "account_id",
            "type",
            "label",
            "origin",
            "login_status",
            "username",
            "cookie",
            "access_token",
            "refresh_token",
            "user_id",
            "quota",
            // The desktop retry sends the refused stamp so an automatic
            // session-limit refusal can be retried deliberately.
            "retry_limit_at",
        ],
        "remember" => &["account_id", "remember", "auto_grouping"],
        _ => return Err(LOGIN),
    };
    if p.as_object()
        .is_none_or(|o| o.keys().any(|k| !allowed.contains(&k.as_str())))
    {
        return Err(LOGIN);
    }
    for k in ["remember_password", "auto_grouping", "pending_account"] {
        if p.get(k).is_some_and(|v| !v.is_boolean()) {
            return Err(LOGIN);
        }
    }
    if p.get("retry_limit_at").is_some_and(|v| !v.is_string()) {
        return Err(LOGIN);
    }
    if !trusted_browser
        && (op == "restore" && !native
            || !native
                && ["cookie", "access_token", "refresh_token", "user_id"]
                    .iter()
                    .any(|k| p.get(k).is_some()))
    {
        return Err(LOGIN);
    }
    // A session rotation waiting for persistence must not be displaced by a
    // host restore based on older credentials.
    let mut session_lock = app.relay_sessions.lock(aid).await;
    if session_lock.is_some() && op == "restore" {
        return Err(CONFLICT);
    }
    let baseline = {
        let core = app.core.lock().map_err(|_| IO)?;
        if core.relay.dirty() {
            return Err(CONFLICT);
        }
        read(&app.file)?
    };
    let mut doc = parse(baseline.as_deref())?;
    if doc["version"] != 3 {
        return Err(LOGIN);
    }
    let idx = if op == "remember" {
        rows(&doc, "accounts")
            .iter()
            .position(|a| a["id"] == aid)
            .ok_or(LOGIN)?
    } else {
        string(&p["label"], 320)?;
        if !p["label"].is_string() {
            return Err(LOGIN);
        }
        identity(&mut doc, p, op == "login" && p["pending_account"] == true)?
    };
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let issued_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let original = doc["accounts"][idx].clone();
    let mut result = json!({"protocol_version":1});
    let mut capture = None;
    if op == "remember" {
        let remember = p["remember"].as_bool().ok_or(LOGIN)?;
        let a = &mut doc["accounts"][idx];
        if remember {
            let captures = app.relay_sessions.passwords.lock().map_err(|_| IO)?;
            if let Some(c) = captures.get(aid).filter(|c| {
                c.issued == a["session_issued_at"] && c.expires > std::time::Instant::now()
            }) {
                a["password"] = c.password.clone().into()
            }
        } else {
            a["password"] = "".into()
        }
        a["remember_password"] = remember.into();
        if let Some(auto_grouping) = p.get("auto_grouping") {
            a["auto_grouping"] = auto_grouping.as_bool().ok_or(LOGIN)?.into();
        }
        a["last_updated_at"] = now.clone().into();
        result["account_id"] = aid.into();
        result["remember_password"] = remember.into();
        result["password_saved"] = (!text(&a["password"]).is_empty()).into();
    } else {
        let status = if op == "login" {
            "signed_in"
        } else {
            text(&p["login_status"])
        };
        if op == "restore" && !p["quota"].is_null() && !p["quota"].is_number() {
            return Err(RESTORE);
        }
        let mut report = status;
        match status {
            "signed_in" => {
                let username = string(&p["username"], 320)?.trim();
                let password = string(&p["password"], 4096)?;
                let supplied =
                    !text(&p["cookie"]).is_empty() || !text(&p["access_token"]).is_empty();
                let values = if supplied {
                    p.clone()
                } else {
                    if op != "login" || username.is_empty() || password.is_empty() {
                        return Err(LOGIN);
                    }
                    password_login(
                        &app.relay_http,
                        &app.client,
                        &origin(&p["origin"])?,
                        text(&p["type"]),
                        username,
                        password,
                    )
                    .await?
                };
                let username = string(&values["username"], 320)?.trim();
                if username.is_empty() {
                    return Err(LOGIN);
                }
                if !trusted_browser
                    && original["username"].is_string()
                    && !text(&original["username"]).is_empty()
                    && original["username"] != username
                    && text(&p["username"]) != text(&original["username"])
                {
                    return Err(LOGIN);
                }
                let mut session = json!({});
                for k in ["cookie", "access_token", "refresh_token"] {
                    let v = string(&values[k], 32768)?.trim();
                    if !v.is_empty() {
                        session[k] = v.into()
                    }
                }
                let a = &mut doc["accounts"][idx];
                if let Some(id) =
                    ident(&values["user_id"]).filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                {
                    a["user_id"] = id.into()
                }
                a["username"] = username.into();
                a["login_status"] = status.into();
                a["login_observed_at"] = now.clone().into();
                if trusted_browser {
                    a["remember_session"] = true.into();
                }
                if a["remember_session"] != false {
                    if a["session"] != session {
                        a["session_issued_at"] = issued_at.clone().into()
                    }
                    a["session"] = session;
                }
                if op == "login" {
                    a["session_limit_at"] = "".into();
                    a["auto_login_unconfirmed"] = false.into();
                    for k in ["remember_password", "auto_grouping"] {
                        if let Some(v) = p.get(k) {
                            a[k] = v.as_bool().ok_or(LOGIN)?.into()
                        }
                    }
                    if a["remember_password"] == true && !password.is_empty() {
                        a["password"] = password.into()
                    }
                    if a["remember_password"] != true {
                        a["password"] = "".into()
                    }
                    if p["remember_password"].is_null() && !password.is_empty() {
                        capture = Some(Captured {
                            password: password.into(),
                            issued: a["session_issued_at"].clone(),
                            expires: std::time::Instant::now() + Duration::from_secs(300),
                        })
                    }
                    a["resources"] = json!([]);
                    a["groups"] = json!([]);
                    a["resource_status"] = "idle".into();
                    a["resource_error"] = "none".into();
                    a["balance_observed_at"] = "".into();
                }
                a["last_updated_at"] = now.into();
            }
            "unknown" | "expired" | "signed_out" if op == "restore" => {
                // A host without a cached session cannot invalidate a live Core session.
                let retry_stamp = crate::relay::normalized_timestamp(p.get("retry_limit_at"), true);
                let retry_limit = !retry_stamp.is_empty()
                    && retry_stamp
                        == crate::relay::normalized_timestamp(
                            original.get("session_limit_at"),
                            true,
                        );
                if !retry_stamp.is_empty() && !retry_limit {
                    // The stamp scopes a deliberate retry to the refusal the
                    // person saw. Replaying it after success or a new refusal
                    // must not spend another station login attempt.
                    report = text(&original["login_status"]);
                } else {
                    let station = Station::new(app, &doc, &original);
                    let observed = match station {
                        Ok(st) => match st.profile().await {
                            Ok(_) => Some("signed_in"),
                            Err(REJECTED) => Some("expired"),
                            _ => None,
                        },
                        Err(_) => {
                            if status == "unknown" {
                                None
                            } else {
                                Some(status)
                            }
                        }
                    };
                    let mut retried = None;
                    if retry_limit && observed.is_none() && status == "unknown" {
                        return Err((
                            "relay_restore_unavailable",
                            "The saved session could not be verified",
                        ));
                    }
                    if observed == Some("expired")
                        && retry_limit
                        && original["remember_password"] == true
                        && !text(&original["password"]).is_empty()
                        && !text(&original["username"]).is_empty()
                    {
                        let station_origin = rows(&doc, "stations")
                            .iter()
                            .find(|station| station["id"] == original["station_id"])
                            .map(|station| &station["origin"])
                            .unwrap_or(&original["origin"]);
                        match password_login(
                            &app.relay_http,
                            &app.client,
                            &origin(station_origin)?,
                            text(&original["type"]),
                            text(&original["username"]),
                            text(&original["password"]),
                        )
                        .await
                        {
                            Ok(values) => {
                                if ident(&values["user_id"])
                                    .zip(ident(&original["user_id"]))
                                    .is_some_and(|(new, old)| new != old)
                                {
                                    return Err(FAILED);
                                }
                                let username = string(&values["username"], 320)?.trim();
                                if username.is_empty() {
                                    return Err(LOGIN);
                                }
                                let mut session = json!({});
                                for k in ["cookie", "access_token", "refresh_token"] {
                                    let value = string(&values[k], 32768)?.trim();
                                    if !value.is_empty() {
                                        session[k] = value.into();
                                    }
                                }
                                let a = &mut doc["accounts"][idx];
                                a["username"] = username.into();
                                if let Some(id) = ident(&values["user_id"])
                                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                                {
                                    a["user_id"] = id.into();
                                }
                                if original["remember_session"] == false {
                                    a["session"] = json!({});
                                    a["session_issued_at"] = "".into();
                                } else {
                                    if a["session"] != session {
                                        a["session_issued_at"] = issued_at.clone().into();
                                    }
                                    a["session"] = session;
                                }
                                a["login_status"] = "signed_in".into();
                                a["login_observed_at"] = now.clone().into();
                                a["auto_login_unconfirmed"] = true.into();
                                a["session_limit_at"] = "".into();
                                a["resource_status"] = "idle".into();
                                a["resource_error"] = "none".into();
                                a["last_updated_at"] = now.clone().into();
                                retried = Some("signed_in");
                            }
                            Err(error) if error == LIMIT => {
                                // A fresh cap refusal moves the stamp so the
                                // refused retry stamp cannot be replayed.
                                let a = &mut doc["accounts"][idx];
                                a["login_status"] = "expired".into();
                                a["login_observed_at"] = now.clone().into();
                                a["session_limit_at"] = now.clone().into();
                                a["last_updated_at"] = now.clone().into();
                                retried = Some("expired");
                            }
                            Err(_) => return Err(RESTORE),
                        }
                    }
                    if let Some(retried) = retried {
                        report = retried;
                    } else if let Some(observed) = observed {
                        let a = &mut doc["accounts"][idx];
                        a["login_status"] = observed.into();
                        a["login_observed_at"] = now.clone().into();
                        report = observed
                    } else {
                        report = original["login_status"].as_str().unwrap_or("unknown")
                    }
                }
            }
            _ => return Err(RESTORE),
        }
        result["login_status"] = report.into();
        result["username"] = doc["accounts"][idx]["username"]
            .as_str()
            .unwrap_or("")
            .into();
    }
    if app.admin.auth(headers) != Some(auth) {
        return Err(LOGIN);
    }
    let mut core = app.core.lock().map_err(|_| IO)?;
    if core.relay.dirty() || read(&app.file)? != baseline {
        return Err(CONFLICT);
    }
    if doc["accounts"][idx] != original || op == "login" {
        save(
            &crate::relay::data_path(&app.file, "relay-accounts.json"),
            &serde_json::to_string_pretty(&crate::relay::durable_document(&doc)).map_err(|_| IO)?,
        )
        .map_err(|_| IO)?;
        core.reset_disk_domains(app, &["relay_accounts"]);
        if op != "restore"
            || ["username", "login_status"]
                .iter()
                .any(|k| doc["accounts"][idx][k] != original[k])
        {
            core.rev += 1;
            app.activity.publish(core.rev, "relay.login");
        }
    }
    if op == "login" || result["login_status"] == "signed_in" {
        app.relay_sessions.clear_refusal(aid);
    }
    if op == "login" {
        *session_lock = None;
    }
    if op != "restore" {
        let mut captures = app.relay_sessions.passwords.lock().map_err(|_| IO)?;
        let actual = text(&doc["accounts"][idx]["id"]);
        captures.retain(|k, c| k != actual && c.expires > std::time::Instant::now());
        if let Some(c) = capture {
            captures.insert(actual.into(), c);
        }
    }
    result["revision"] = core.rev.into();
    let account_id = text(&doc["accounts"][idx]["id"]).to_owned();
    let auto_group = doc["accounts"][idx]["auto_grouping"] == true
        && (op == "login" || p.get("auto_grouping") == Some(&Value::Bool(true)));
    drop(core);
    if auto_group {
        app.maintenance.group(&account_id);
    }
    Ok((result, account_id))
}

async fn update(app: &Shared, headers: &HeaderMap, op: &str, p: &Value) -> Result<Value, Failure> {
    update_inner(app, headers, op, p, false)
        .await
        .map(|(result, _)| result)
}

pub(crate) async fn session_retry(
    app: &Shared,
    session: &str,
    payload: &Value,
) -> Result<Value, Failure> {
    let invalid = ("invalid_action", "A session limit refusal is required");
    let Some(data) = payload.as_object() else {
        return Err(invalid);
    };
    if data.len() != 5
        || data.keys().any(|key| {
            !matches!(
                key.as_str(),
                "id" | "type" | "label" | "origin" | "refused_at"
            )
        })
        || data
            .get("refused_at")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err(invalid);
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {session}").parse().map_err(|_| LOGIN)?,
    );
    let restore = json!({
        "account_id":data["id"],
        "type":data["type"],
        "label":data["label"],
        "origin":data["origin"],
        "login_status":"unknown",
        "retry_limit_at":data["refused_at"],
    });
    let (mut result, _) = update_inner(app, &headers, "restore", &restore, false).await?;
    let revision = result
        .as_object_mut()
        .and_then(|object| object.remove("revision"))
        .unwrap_or_else(|| json!(0));
    Ok(json!({"revision":revision,"action_summary":result}))
}

pub(crate) async fn accept_browser_login(
    app: &Shared,
    headers: &HeaderMap,
    payload: &Value,
) -> Result<(Value, String), Failure> {
    update_inner(app, headers, "login", payload, true).await
}

pub(crate) fn remember_browser_password(
    app: &Shared,
    account_id: &str,
    password: &str,
) -> Result<(), Failure> {
    if password.is_empty() {
        return Ok(());
    }
    let raw = read(&app.file)?.ok_or(LOGIN)?;
    let doc = parse(Some(&raw))?;
    let account = rows(&doc, "accounts")
        .iter()
        .find(|account| account["id"] == account_id)
        .ok_or(LOGIN)?;
    let issued = account["session_issued_at"].clone();
    let mut captures = app.relay_sessions.passwords.lock().map_err(|_| IO)?;
    captures.retain(|_, captured| captured.expires > std::time::Instant::now());
    captures.insert(
        account_id.into(),
        Captured {
            password: password.into(),
            issued,
            expires: std::time::Instant::now() + Duration::from_secs(600),
        },
    );
    Ok(())
}

pub async fn handle(
    State(app): State<Shared>,
    axum::extract::Path(op): axum::extract::Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !matches!(op.as_str(), "login" | "restore" | "remember" | "auto-login") {
        return crate::admin::ipc_route_not_found();
    }
    if app.admin.auth(&headers).is_none() {
        return crate::admin::ipc_unauthorized();
    }
    let body = match crate::admin::message::decode_object(&body) {
        Ok(body) => body,
        Err(error) => {
            return crate::admin::ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                error.code,
                error.message,
                false,
            );
        }
    };
    if op == "auto-login" {
        let Some(account_id) = body
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty() && value.len() <= 128)
        else {
            return crate::admin::ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "invalid_request",
                "Relay account id is required",
                false,
            );
        };
        if body.as_object().is_none_or(|object| object.len() != 1) {
            return crate::admin::ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "invalid_request",
                "Relay automatic sign-in parameters are invalid",
                false,
            );
        }
        return if relogin_saved_password(&app, account_id).await {
            Json(json!({"account_id":account_id,"login_status":"signed_in"})).into_response()
        } else {
            crate::admin::ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "relay_login_unconfirmed",
                "The saved password did not restore a confirmed station session",
                false,
            )
        };
    }
    match update(&app, &headers, &op, &body).await {
        Ok(v) => Json(v).into_response(),
        Err((code, message)) => {
            crate::admin::ipc_error(StatusCode::BAD_REQUEST, "invalid", code, message, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> Value {
        json!({
            "version":3,
            "stations":[{
                "id":"site-one","name":"Relay A",
                "origin":"https://RELAY.example.test:443","type":"newapi"
            }],
            "accounts":[{
                "id":"account-one","station_id":"site-one","type":"newapi",
                "label":"One","username":"one@example.test"
            }],
            "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
        })
    }

    #[test]
    fn identity_matches_preserved_station_origin_canonically() {
        let mut doc = document();
        let existing = json!({
            "account_id":"account-one","type":"newapi","label":"One",
            "origin":"https://relay.example.test","username":"one@example.test"
        });
        assert_eq!(identity(&mut doc, &existing, false), Ok(0));

        let pending = json!({
            "account_id":"account-two","type":"newapi","label":"Two",
            "origin":"https://relay.example.test","username":"two@example.test"
        });
        assert_eq!(identity(&mut doc, &pending, true), Ok(1));
        assert_eq!(doc["stations"].as_array().unwrap().len(), 1);
        assert_eq!(
            doc["stations"][0]["origin"],
            "https://RELAY.example.test:443"
        );
        assert_eq!(doc["accounts"][1]["station_id"], "site-one");

        let selected = json!({
            "account_id":"account-three","type":"newapi","label":"Three",
            "origin":"https://relay.example.test","station_id":"site-one",
            "station_origin":"https://other.example.test","username":"three@example.test"
        });
        assert_eq!(identity(&mut doc, &selected, true), Ok(2));
        assert_eq!(doc["stations"].as_array().unwrap().len(), 1);
        assert_eq!(doc["accounts"][2]["station_id"], "site-one");
    }

    #[test]
    fn identity_creates_a_station_with_preserved_authority_spelling() {
        let mut doc = json!({
            "version":3,"stations":[],"accounts":[],
            "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
        });
        let pending = json!({
            "account_id":"account-one","type":"newapi","label":"Relay A",
            "origin":"https://RELAY.example.test:443/v1/","station_name":"Relay A",
            "username":"one@example.test"
        });
        assert_eq!(identity(&mut doc, &pending, true), Ok(0));
        assert_eq!(
            doc["stations"][0]["origin"],
            "https://RELAY.example.test:443"
        );
        assert_eq!(doc["accounts"][0]["station_id"], doc["stations"][0]["id"]);

        let mismatch = json!({
            "account_id":"account-two","type":"newapi","label":"Other",
            "origin":"https://relay.example.test",
            "station_origin":"https://other.example.test","username":"two@example.test"
        });
        assert_eq!(identity(&mut doc, &mismatch, true), Err(LOGIN));
    }

    #[tokio::test]
    async fn oversized_successful_login_response_is_rejected() {
        use axum::{
            Router,
            body::Body,
            http::{HeaderValue, header},
            response::Response,
            routing::post,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/user/login",
            post(|| async {
                let mut response = Response::new(Body::from(" ".repeat(2 * 1024 * 1024 + 1)));
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                response
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let http = RelayHttp::open(&directory.path().join("relay-http.json")).unwrap();
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let result = password_login(
            &http,
            &client,
            &format!("http://{address}"),
            "newapi",
            "user",
            "password",
        )
        .await;
        assert_eq!(result, Err(DENIED));
        server.abort();
    }
}
