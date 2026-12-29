//! WorkBuddy's authorized HTTP API. Each region has its own credentials.
use super::*;
use std::sync::LazyLock;

/// The official client identity the API reads answer under. The CN gateway
/// answers /v3/config per account named by X-User-Id / X-Domain and refuses a
/// bare bearer read; the staged library stamps these on every API request.
fn api_headers(
    mut request: reqwest::RequestBuilder,
    desktop: Option<&auth::DesktopCredential>,
    catalog: bool,
    global: bool,
    origin: &str,
) -> reqwest::RequestBuilder {
    request = request
        .header("accept", "application/json")
        .header(
            "user-agent",
            if catalog && !global {
                "WorkBuddy/5.8.3 WorkBuddy/5.8.3 CLI/2.161.0"
            } else {
                "WorkBuddy/5.8.3"
            },
        )
        .header("x-requested-with", "XMLHttpRequest")
        .header("x-codebuddy-request", "1")
        .header("accept-language", if global { "en-US" } else { "zh-CN" })
        .header("origin", origin)
        .header("referer", format!("{origin}/"));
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
        let origin = if self.provider == CN {
            "https://www.codebuddy.cn"
        } else {
            "https://www.workbuddy.ai"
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
        let response = response.error_for_status()?;
        if catalog && self.provider == CN && !response.status().is_success() {
            // The staged library degrades a refused /v3/config read to the
            // legacy personal-models directory instead of emptying the region.
            let legacy = client.get(format!(
                "{}/v2/enterprises/personal/models",
                self.base.trim_end_matches("/v2")
            ));
            let legacy = api_headers(legacy, desktop.as_ref(), true, false, origin)
                .bearer_auth(key)
                .send()
                .await?;
            if legacy.status() == 401 {
                return Ok(signed_out());
            }
            let doc: Value = legacy.error_for_status()?.json().await?;
            anyhow::ensure!(doc["code"] == 0, "WorkBuddy API rejected request");
            let data = &doc["data"];
            let mut status = signed_in();
            if let Some(nickname) = data["nickname"].as_str() {
                status["nickname"] = nickname.into();
            }
            status["models"] = models(data)?.into();
            return Ok(status);
        }
        let doc: Value = response.json().await?;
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
        if raw["disabled"] == true || roster.as_ref().is_some_and(|r| !r.contains(&id)) {
            continue;
        }
        let Some(input) = positive_catalog_int(&raw["maxInputTokens"]) else {
            continue;
        };
        let Some(output) = positive_catalog_int(&raw["maxOutputTokens"]) else {
            continue;
        };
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
}
