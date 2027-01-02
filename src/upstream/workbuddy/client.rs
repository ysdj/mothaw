//! WorkBuddy's authorized HTTP API. Each region has its own credentials.
use super::*;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::sync::LazyLock;

/// The app's product identity, which is what CN `/v3/config` answers: the app
/// version twice and the CLI version once, byte for byte the header the app
/// sends. Any other identity answers a strict subset without the cli roster.
const PRODUCT_UA: &str = "WorkBuddy/5.8.3 WorkBuddy/5.8.3 CLI/2.161.0";
/// The app channel's identity: the app version alone.
const APP_UA: &str = "WorkBuddy/5.8.3";
/// Everything but the unreserved characters, for one path segment.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// The official client identity the API reads answer under. The CN gateway
/// answers /v3/config per account named by X-User-Id / X-Domain and refuses a
/// bare bearer read; the staged library stamps these on every API request.
fn api_headers(
    request: reqwest::RequestBuilder,
    desktop: Option<&auth::DesktopCredential>,
    catalog: bool,
    global: bool,
    origin: &str,
) -> reqwest::RequestBuilder {
    identity_headers(
        request
            .header("accept", "application/json")
            .header(
                "user-agent",
                if catalog && !global {
                    PRODUCT_UA
                } else {
                    APP_UA
                },
            )
            .header("x-requested-with", "XMLHttpRequest")
            .header("x-codebuddy-request", "1")
            .header("accept-language", if global { "en-US" } else { "zh-CN" })
            .header("origin", origin)
            .header("referer", format!("{origin}/")),
        desktop,
    )
}

/// The account the gateway names a request by.
fn identity_headers(
    mut request: reqwest::RequestBuilder,
    desktop: Option<&auth::DesktopCredential>,
) -> reqwest::RequestBuilder {
    if let Some(credential) = desktop {
        if !credential.uid.is_empty() {
            request = request.header("x-user-id", &credential.uid);
            if !credential.enterprise_id.is_empty() {
                request = request
                    .header("x-enterprise-id", &credential.enterprise_id)
                    .header("x-tenant-id", &credential.enterprise_id);
            }
        }
        if !credential.domain.is_empty() {
            request = request.header("x-domain", &credential.domain);
        }
    }
    request
}

/// The upstream states a catalog rate the way its own UI does (`x0.79`,
/// `x0.79 credits`); the staged library's `parseCreditMultiplier` reads the
/// number out of that string. A plain number parse answers None for every
/// live entry, which left the pane's 倍率 column and 跟随倍率 empty.
fn credit_multiplier(value: &Value) -> Option<f64> {
    static RATE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)x\s*([0-9]*\.?[0-9]+)").unwrap());
    let raw = value.as_str()?;
    let captures = RATE.captures(raw)?;
    let parsed: f64 = captures.get(1)?.as_str().parse().ok()?;
    (parsed.is_finite() && parsed >= 0.).then_some(parsed)
}

pub(super) struct Region {
    pub provider: &'static str,
    pub base: String,
    billing: String,
    pub auth: auth::Source,
}
impl Region {
    pub fn load(provider: &'static str) -> Self {
        let global = provider == GLOBAL;
        let stem = if global {
            "YOUNG_ROUTER_WORKBUDDY_GLOBAL"
        } else {
            "YOUNG_ROUTER_WORKBUDDY"
        };
        let base = std::env::var(format!("{stem}_BASE")).unwrap_or_else(|_| {
            if global {
                "https://www.workbuddy.ai/v2"
            } else {
                "https://copilot.tencent.com/v2"
            }
            .into()
        });
        let base = base.trim_end_matches('/').to_owned();
        let origin = base.trim_end_matches("/v2");
        let billing = if origin == "https://copilot.tencent.com" {
            "https://www.codebuddy.cn"
        } else {
            origin
        }
        .to_owned();
        let auth = auth::Source::load(stem);
        Self {
            provider,
            base,
            billing,
            auth,
        }
    }
    pub fn status(&self, state: &str) -> Value {
        json!({"state":state,"domain":if self.provider==CN{"www.codebuddy.cn"}else{"www.workbuddy.ai"},"signInSource":"api_key","appProfile":self.provider,"displayName":display_name(self.provider),"reason":state.replace('-',"_")})
    }
    pub async fn read(&self, client: &reqwest::Client, catalog: bool) -> Result<Value> {
        let signed_out = || self.status("signed-out");
        // A desktop sign-in carries its own account statement; the API reads
        // below do not always name the user, so seed it from the credential.
        let desktop = self.auth.desktop().await;
        let key = match self.auth.state().await {
            Ok(Some(key)) => key,
            Ok(None) => return Ok(signed_out()),
            Err(reason) => {
                let mut status = self.status("error");
                status["reason"] = reason.into();
                status["signInSource"] = "auth_file".into();
                return Ok(status);
            }
        };
        let signed_in = || {
            let mut status = self.status("signed-in");
            if desktop.is_some() {
                status["signInSource"] = "desktop".into();
            }
            if let Some(credential) = &desktop {
                if let Some(nickname) = &credential.nickname {
                    status["nickname"] = nickname.clone().into();
                }
                if !credential.domain.is_empty() {
                    status["domain"] = credential.domain.clone().into();
                }
            }
            status
        };
        let origin = if self.provider == CN {
            "https://www.codebuddy.cn"
        } else {
            "https://www.workbuddy.ai"
        };
        if catalog && self.provider == CN {
            // The app's own product document first; the legacy personal
            // directory when that read fails or resolves to no usable model.
            let mut failure = None;
            let mut answer = None;
            for path in ["/v3/config", "/v2/enterprises/personal/models"] {
                let read = self
                    .catalog_document(client, &key, desktop.as_ref(), origin, path)
                    .await;
                match read {
                    Ok(Some(data)) => match models(&data) {
                        Ok(rows) if !rows.is_empty() => {
                            answer = Some((data, rows));
                            break;
                        }
                        Ok(_) => {
                            failure = Some(anyhow::anyhow!(
                                "WorkBuddy model catalog resolved to an empty list"
                            ));
                        }
                        Err(error) => failure = Some(error),
                    },
                    Ok(None) => return Ok(signed_out()),
                    Err(error) => failure = Some(error),
                }
            }
            let Some((data, mut rows)) = answer else {
                return Err(failure
                    .unwrap_or_else(|| anyhow::anyhow!("WorkBuddy model catalog is unavailable")));
            };
            // The enterprise account's custom models ride beside either
            // document, appended in their own order and never by a known id.
            for model in self
                .enterprise_models(client, &key, desktop.as_ref(), origin)
                .await
            {
                if rows.iter().any(|row| row["id"] == model["id"]) {
                    continue;
                }
                rows.push(model);
            }
            apply_paid_fallbacks(&mut rows, &data);
            let mut status = signed_in();
            if let Some(nickname) = data["nickname"].as_str() {
                status["nickname"] = nickname.into();
            }
            status["models"] = rows.into();
            return Ok(status);
        }
        let request = if catalog {
            client.get(format!("{}/v3/config", self.base.trim_end_matches("/v2")))
        } else if self.provider == CN {
            client
                .post(format!(
                    "{}/billing/meter/get-user-resource-summary",
                    self.billing
                ))
                .json(&json!({}))
        } else {
            let now = chrono::Local::now();
            let format = "%Y-%m-%d %H:%M:%S";
            client.post(format!("{}/v2/billing/meter/get-user-resource",self.billing)).json(&json!({"PageNumber":1,"PageSize":100,"ProductCode":"p_tcaca","Status":[0,3],"PackageEndTimeRangeBegin":now.format(format).to_string(),"PackageEndTimeRangeEnd":(now+chrono::Duration::days(36866)).format(format).to_string()}))
        };
        let response = api_headers(
            request,
            desktop.as_ref(),
            catalog,
            self.provider == GLOBAL,
            origin,
        )
        .bearer_auth(&key)
        .send()
        .await?;
        if response.status() == 401 {
            return Ok(signed_out());
        }
        let doc: Value = response.error_for_status()?.json().await?;
        anyhow::ensure!(doc["code"] == 0, "WorkBuddy API rejected request");
        let data = &doc["data"];
        let mut status = signed_in();
        if let Some(nickname) = data["nickname"].as_str() {
            status["nickname"] = nickname.into();
        }
        if catalog {
            status["models"] = models(data)?.into();
        } else {
            status["credits"] = json!({"total":balance(self.provider,data)?});
        }
        Ok(status)
    }

    /// One catalog document's `data`, or None when the upstream rejected the
    /// credential. The headers are the app's own product identity, which is
    /// what `/v3/config` answers per account.
    async fn catalog_document(
        &self,
        client: &reqwest::Client,
        key: &str,
        desktop: Option<&auth::DesktopCredential>,
        origin: &str,
        path: &str,
    ) -> Result<Option<Value>> {
        let request = client
            .get(format!("{}{path}", self.base.trim_end_matches("/v2")))
            .header("accept", "application/json")
            .header("user-agent", PRODUCT_UA)
            .header("origin", origin)
            .header("referer", format!("{origin}/"));
        let response = identity_headers(request, desktop)
            .bearer_auth(key)
            .send()
            .await?;
        if response.status() == 401 {
            return Ok(None);
        }
        let doc: Value = response.error_for_status()?.json().await?;
        anyhow::ensure!(doc["code"] == 0, "WorkBuddy API rejected request");
        Ok(Some(doc["data"].clone()))
    }

    /// The enterprise account's custom models, which only the
    /// enterprise-scoped console endpoint publishes and the desktop app merges
    /// client-side. The read is best-effort and silent: an absent id, a
    /// transport failure, a non-2xx answer, a non-zero envelope and a bad
    /// payload all read as no rows, never as a failed catalog.
    async fn enterprise_models(
        &self,
        client: &reqwest::Client,
        key: &str,
        desktop: Option<&auth::DesktopCredential>,
        origin: &str,
    ) -> Vec<Value> {
        let Some(enterprise_id) = desktop
            .map(|credential| credential.enterprise_id.as_str())
            .filter(|id| !id.is_empty())
        else {
            return Vec::new();
        };
        let request = client
            .get(format!(
                "{}/console/enterprises/{}/config/models",
                self.billing,
                utf8_percent_encode(enterprise_id, PATH_SEGMENT)
            ))
            .header("accept", "application/json, text/plain, */*")
            .header("user-agent", PRODUCT_UA)
            .header("origin", origin)
            .header("referer", format!("{origin}/"))
            .header("x-requested-with", "XMLHttpRequest")
            .header("x-request-id", uuid::Uuid::new_v4().simple().to_string());
        let Ok(response) = identity_headers(request, desktop)
            .bearer_auth(key)
            .send()
            .await
        else {
            return Vec::new();
        };
        if !response.status().is_success() {
            return Vec::new();
        }
        let Ok(doc) = response.json::<Value>().await else {
            return Vec::new();
        };
        if doc["code"] != 0 {
            return Vec::new();
        }
        let data = &doc["data"];
        data.as_array()
            .or_else(|| data["models"].as_array())
            .into_iter()
            .flatten()
            .filter_map(model_row)
            .collect()
    }
}
fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .filter(|f| f.is_finite())
}
fn balance(provider: &str, data: &Value) -> Result<f64> {
    let accounts = if provider == CN {
        &data["Packages"]
    } else {
        &data["Response"]["Data"]["Accounts"]
    };
    let mut total = 0.0;
    for row in accounts.as_array().context("Missing WorkBuddy balance")? {
        let amount = if provider == CN {
            number(&row["CycleRemainCapacity"])
        } else {
            let unit = row["CapacityUnit"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if if unit.is_empty() {
                row["SubProductCode"]
                    .as_str()
                    .is_some_and(|s| s.to_ascii_lowercase().contains("resource_points"))
            } else {
                !matches!(unit.as_str(), "credit" | "credits")
            } {
                continue;
            }
            if row["CapacityType"] != 4
                && ["ExpiredTime", "CycleEndTime"]
                    .iter()
                    .find_map(|k| {
                        chrono::NaiveDateTime::parse_from_str(row[k].as_str()?, "%Y-%m-%d %H:%M:%S")
                            .ok()
                    })
                    .is_some_and(|end| end <= chrono::Local::now().naive_local())
            {
                continue;
            }
            [
                "CycleCapacityRemainPrecise",
                "CycleCapacityRemain",
                "CapacityRemainPrecise",
                "CapacityRemain",
            ]
            .iter()
            .find_map(|k| number(&row[k]))
        };
        total += amount.context("Invalid WorkBuddy credit value")?.max(0.);
    }
    anyhow::ensure!(total.is_finite(), "Invalid WorkBuddy balance");
    Ok(total)
}
/// One catalog row in the shape the pane and the gateway read. None for a row
/// the upstream does not offer as a model: no id, disabled, or no window.
fn model_row(raw: &Value) -> Option<Value> {
    let id = raw["id"].as_str().filter(|s| !s.is_empty())?;
    if raw["disabled"] == true {
        return None;
    }
    let input = positive_catalog_int(&raw["maxInputTokens"])?;
    let output = positive_catalog_int(&raw["maxOutputTokens"])?;
    let mut model = json!({"id":id,"name":raw["name"].as_str().filter(|s|!s.is_empty()).unwrap_or(id),"contextWindow":input,"maxTokens":output,"supportsImages":raw["disabledMultimodal"]!=true && raw["supportsImages"]==true,"reasoning":raw["reasoning"]});
    if let Some(rate) = credit_multiplier(&raw["credits"]) {
        model["creditMultiplier"] = json!(rate);
    }
    for k in [
        "publicName",
        "defaultContextWindow",
        "supportedContextWindows",
        "supportsToolCall",
    ] {
        if let Some(v) = raw.get(k) {
            model[k] = v.clone();
        }
    }
    if let Some(rate) = crate::account_credits::model_rate(&model) {
        model["rate"] = json!(rate);
    }
    Some(model)
}

/// Attach the official free → paid line from the catalog's
/// `productFeaturesConfig.ModelRateLimitCap.lines`. Both ids must already be
/// present in the selected catalog; a missing paid model is not a pairing.
fn apply_paid_fallbacks(models: &mut [Value], data: &Value) {
    let lines = data
        .get("productFeaturesConfig")
        .and_then(|features| features.get("ModelRateLimitCap"))
        .and_then(|cap| cap.get("lines"))
        .and_then(Value::as_array);
    let Some(lines) = lines else { return };
    let ids: std::collections::HashSet<String> = models
        .iter()
        .filter_map(|model| model["id"].as_str())
        .map(str::to_owned)
        .collect();
    let mut paid_by_free = std::collections::HashMap::new();
    for line in lines {
        let Some(free_id) = line
            .get("freeId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(paid_id) = line
            .get("paidId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if free_id == paid_id || !ids.contains(free_id) || !ids.contains(paid_id) {
            continue;
        }
        paid_by_free.insert(free_id.to_owned(), paid_id.to_owned());
    }
    if paid_by_free.is_empty() {
        return;
    }
    for model in models {
        if let Some(paid_id) = model["id"].as_str().and_then(|id| paid_by_free.get(id)) {
            model["paidFallbackId"] = json!(paid_id);
        }
    }
}

fn models(data: &Value) -> Result<Vec<Value>> {
    let roster = data["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|agent| agent["name"] == "cli")
        .and_then(|agent| agent["models"].as_array());
    // The cli roster names the chat-capable models in its declared order; an
    // absent or empty roster exposes the whole parsed catalog, as the staged
    // library's selectCliModels does.
    let roster: Option<Vec<&str>> = roster
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<&str>>()
        })
        .filter(|entries: &Vec<&str>| !entries.is_empty());
    let mut models = Vec::new();
    for raw in data["models"]
        .as_array()
        .context("Missing WorkBuddy models")?
    {
        let Some(id) = raw["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        // `auto` (CN) and `default-model` (global) are routing decisions the
        // gateway resolves per request, not models with a price of their own.
        if matches!(id, "auto" | "default-model") {
            continue;
        }
        if roster.as_ref().is_some_and(|r| !r.contains(&id)) {
            continue;
        }
        let Some(model) = model_row(raw) else {
            continue;
        };
        models.push(model);
    }
    if let Some(order) = roster {
        // Follow the roster's declared order, not the document's row order.
        models.sort_by_key(|model| {
            order
                .iter()
                .position(|id| Some(*id) == model["id"].as_str())
                .unwrap_or(order.len())
        });
    }
    apply_paid_fallbacks(&mut models, data);
    Ok(models)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_rates_read_the_upstreams_credit_strings() {
        assert_eq!(credit_multiplier(&json!("x0.79 credits")), Some(0.79));
        assert_eq!(credit_multiplier(&json!("X 0.26")), Some(0.26));
        assert_eq!(credit_multiplier(&json!("x0.0")), Some(0.0));
        assert_eq!(credit_multiplier(&json!("限时免费")), None);
        assert_eq!(credit_multiplier(&json!("")), None);
        assert_eq!(credit_multiplier(&json!(0.5)), None);
    }
    #[test]
    fn catalog_paid_fallbacks_require_an_official_pair_of_present_ids() {
        let data = json!({
            "models": [
                {"id":"free","name":"Free","maxInputTokens":1000,"maxOutputTokens":100},
                {"id":"paid-a","name":"Paid A","maxInputTokens":1000,"maxOutputTokens":100},
                {"id":"paid-b","name":"Paid B","maxInputTokens":1000,"maxOutputTokens":100},
                {"id":"lonely","name":"Lonely","maxInputTokens":1000,"maxOutputTokens":100}
            ],
            "productFeaturesConfig": {"ModelRateLimitCap": {"lines": [
                {"freeId":"free","paidId":"paid-a"},
                {"freeId":" free ","paidId":" paid-b "},
                {"freeId":"missing","paidId":"paid-a"},
                {"freeId":"paid-a","paidId":"paid-a"},
                {"freeId":"free","paidId":" "},
                {"freeId":42,"paidId":"paid-a"},
                null
            ]}}
        });
        let parsed = models(&data).unwrap();
        let paid = |id: &str| {
            parsed
                .iter()
                .find(|model| model["id"] == id)
                .and_then(|model| model.get("paidFallbackId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        assert_eq!(paid("free").as_deref(), Some("paid-b"));
        assert_eq!(paid("paid-a"), None);
        assert_eq!(paid("paid-b"), None);
        assert_eq!(paid("lonely"), None);
    }

    #[test]
    fn catalog_paid_fallbacks_keep_model_ids_case_sensitive() {
        let data = json!({
            "models": [
                {"id":"DeepSeek-V4.1-Flash","name":"Free","maxInputTokens":1000,"maxOutputTokens":100,"credits":"x0.0"},
                {"id":"deepseek-v4.1-flash","name":"Paid","maxInputTokens":1000,"maxOutputTokens":100,"credits":"x0.03"},
                {"id":"DEEPSEEK-V4.1-FLASH","name":"Other","maxInputTokens":1000,"maxOutputTokens":100,"credits":"x1.0"}
            ],
            "productFeaturesConfig": {"ModelRateLimitCap": {"lines": [
                {"freeId":"DeepSeek-V4.1-Flash","paidId":"deepseek-v4.1-flash"},
                {"freeId":"deepseek-v4.1-flash","paidId":"DEEPSEEK-V4.1-FLASH"}
            ]}}
        });
        let parsed = models(&data).unwrap();
        let fallback = |id: &str| {
            parsed
                .iter()
                .find(|model| model["id"] == id)
                .and_then(|model| model["paidFallbackId"].as_str())
        };
        assert_eq!(fallback("DeepSeek-V4.1-Flash"), Some("deepseek-v4.1-flash"));
        assert_eq!(fallback("deepseek-v4.1-flash"), Some("DEEPSEEK-V4.1-FLASH"));
        assert_eq!(fallback("DEEPSEEK-V4.1-FLASH"), None);
    }
    #[test]
    fn catalog_drops_routers_and_follows_the_cli_roster_order() {
        let data = json!({
            "models": [
                {"id":"auto","name":"Auto","maxInputTokens":1000,"maxOutputTokens":100},
                {"id":"default-model","name":"Auto","maxInputTokens":1000,"maxOutputTokens":100},
                {"id":"b","name":"B","maxInputTokens":1000,"maxOutputTokens":100,"credits":"x0.5"},
                {"id":"a","name":"A","maxInputTokens":1000,"maxOutputTokens":100,"credits":"x0.0 credits"},
                {"id":"off-roster","name":"Hidden","maxInputTokens":1000,"maxOutputTokens":100}
            ],
            "agents": [{"name":"cli","models":["a","b"]}]
        });
        let parsed = models(&data).unwrap();
        let ids: Vec<&str> = parsed.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(parsed[0]["rate"], json!(0.0));
        assert_eq!(parsed[1]["creditMultiplier"], json!(0.5));
    }
    #[test]
    fn an_empty_cli_roster_exposes_the_whole_parsed_catalog() {
        let data = json!({
            "models": [{"id":"a","name":"A","maxInputTokens":1000,"maxOutputTokens":100}],
            "agents": [{"name":"cli","models":[]}]
        });
        let parsed = models(&data).unwrap();
        assert_eq!(parsed.len(), 1);
    }

    use axum::{
        Router,
        http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
        routing::get,
    };
    use std::sync::{Arc, Mutex};

    /// A local stand-in for the CN upstream: every read records its path and
    /// headers and answers with the body the test pinned for that path.
    async fn upstream(
        answers: Vec<(&'static str, StatusCode, Value)>,
    ) -> (String, Arc<Mutex<Vec<(String, HeaderMap)>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut app = Router::new();
        for (path, status, body) in answers {
            let seen = seen.clone();
            let body = body.to_string();
            app = app.route(
                path,
                get(move |headers: HeaderMap| {
                    let seen = seen.clone();
                    let body = body.clone();
                    async move {
                        seen.lock().unwrap().push((path.to_owned(), headers));
                        (status, [(CONTENT_TYPE, "application/json")], body)
                    }
                }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, seen)
    }

    fn region(origin: &str) -> Region {
        Region {
            provider: CN,
            base: format!("{origin}/v2"),
            billing: origin.to_owned(),
            auth: auth::Source::Desktop { global: false },
        }
    }

    fn desktop_sign_in(enterprise_id: &str) -> String {
        json!({
            "auth": {
                "accessToken": "token", "domain": "www.codebuddy.cn",
                "expiresAt": 1_800_000_000_000_u64, "lastRefreshTime": 1_798_500_000_000_u64
            },
            "account": {"nickname": "Example", "uid": "u-1", "enterpriseId": enterprise_id}
        })
        .to_string()
    }

    fn row(id: &str) -> Value {
        json!({"id": id, "name": id, "maxInputTokens": 1000, "maxOutputTokens": 100})
    }

    fn paths(seen: &Arc<Mutex<Vec<(String, HeaderMap)>>>) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn model_ids(status: &Value) -> Vec<&str> {
        status["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|model| model["id"].as_str())
            .collect()
    }

    #[tokio::test]
    async fn cn_catalog_falls_back_and_merges_enterprise_models() {
        let _guard = crate::workbuddy::AUTH_ENV
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("workbuddy-desktop.info");
        std::fs::write(&file, desktop_sign_in("e/1")).unwrap();
        unsafe { std::env::set_var("WORKBUDDY_AUTH_FILE", &file) };
        let (origin, seen) = upstream(vec![
            (
                "/v3/config",
                StatusCode::OK,
                json!({"code": 500, "msg": "refused"}),
            ),
            (
                "/v2/enterprises/personal/models",
                StatusCode::OK,
                json!({"code": 0, "data": {
                    "models": [row("a"), row("custom:1")],
                    "agents": [{"name": "cli", "models": ["a", "custom:1"]}]
                }}),
            ),
            (
                "/console/enterprises/e%2F1/config/models",
                StatusCode::OK,
                json!({"code": 0, "data": {"models": [row("custom:1"), row("custom:2")]}}),
            ),
        ])
        .await;
        let status = region(&origin)
            .read(&reqwest::Client::new(), true)
            .await
            .unwrap();
        unsafe { std::env::remove_var("WORKBUDDY_AUTH_FILE") };
        assert_eq!(status["state"], "signed-in");
        assert_eq!(status["nickname"], "Example");
        assert_eq!(model_ids(&status), ["a", "custom:1", "custom:2"]);
        assert_eq!(
            paths(&seen),
            [
                "/v3/config",
                "/v2/enterprises/personal/models",
                "/console/enterprises/e%2F1/config/models"
            ]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen[1].1["user-agent"].to_str().unwrap(), PRODUCT_UA);
        assert_eq!(seen[1].1["x-user-id"].to_str().unwrap(), "u-1");
        assert_eq!(seen[1].1["x-domain"].to_str().unwrap(), "www.codebuddy.cn");
        assert_eq!(seen[2].1["x-enterprise-id"].to_str().unwrap(), "e/1");
        assert_eq!(seen[2].1["x-request-id"].len(), 32);
    }

    #[tokio::test]
    async fn cn_catalog_prefers_the_app_document_and_degrades_on_an_empty_roster() {
        let _guard = crate::workbuddy::AUTH_ENV
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("workbuddy-desktop.info");
        std::fs::write(&file, desktop_sign_in("e-1")).unwrap();
        unsafe { std::env::set_var("WORKBUDDY_AUTH_FILE", &file) };

        // The app document answers; a refused enterprise read stays silent.
        let (origin, seen) = upstream(vec![
            (
                "/v3/config",
                StatusCode::OK,
                json!({"code": 0, "data": {
                    "models": [row("a"), row("off-roster")],
                    "agents": [{"name": "cli", "models": ["a"]}]
                }}),
            ),
            (
                "/console/enterprises/e-1/config/models",
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"code": 500}),
            ),
        ])
        .await;
        let status = region(&origin)
            .read(&reqwest::Client::new(), true)
            .await
            .unwrap();
        assert_eq!(model_ids(&status), ["a"]);
        assert_eq!(
            paths(&seen),
            ["/v3/config", "/console/enterprises/e-1/config/models"]
        );

        // An app document that resolves to no usable model degrades.
        let (origin, seen) = upstream(vec![
            (
                "/v3/config",
                StatusCode::OK,
                json!({"code": 0, "data": {"models": [], "agents": [{"name": "cli", "models": []}]}}),
            ),
            (
                "/v2/enterprises/personal/models",
                StatusCode::OK,
                json!({"code": 0, "data": {
                    "models": [row("b")],
                    "agents": [{"name": "cli", "models": ["b"]}]
                }}),
            ),
            (
                "/console/enterprises/e-1/config/models",
                StatusCode::OK,
                json!({"code": 0, "data": []}),
            ),
        ])
        .await;
        let status = region(&origin)
            .read(&reqwest::Client::new(), true)
            .await
            .unwrap();
        assert_eq!(model_ids(&status), ["b"]);
        assert_eq!(
            paths(&seen),
            [
                "/v3/config",
                "/v2/enterprises/personal/models",
                "/console/enterprises/e-1/config/models"
            ]
        );

        // A rejected credential is signed out, without a second read.
        let (origin, seen) = upstream(vec![(
            "/v3/config",
            StatusCode::UNAUTHORIZED,
            json!({"code": 401}),
        )])
        .await;
        let status = region(&origin)
            .read(&reqwest::Client::new(), true)
            .await
            .unwrap();
        unsafe { std::env::remove_var("WORKBUDDY_AUTH_FILE") };
        assert_eq!(status["state"], "signed-out");
        assert_eq!(paths(&seen), ["/v3/config"]);
    }
}
