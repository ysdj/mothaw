//! WorkBuddy's authorized HTTP API. Each region has its own credentials.
use super::*;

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
        let response = request.bearer_auth(key).send().await?;
        if response.status() == 401 {
            return Ok(signed_out());
        }
        let doc: Value = response.error_for_status()?.json().await?;
        anyhow::ensure!(doc["code"] == 0, "WorkBuddy API rejected request");
        let data = &doc["data"];
        let mut status = self.status("signed-in");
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
    let mut models = Vec::new();
    for raw in data["models"]
        .as_array()
        .context("Missing WorkBuddy models")?
    {
        let Some(id) = raw["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if raw["disabled"] == true || roster.is_some_and(|r| !r.contains(&raw["id"])) {
            continue;
        }
        let Some(input) = positive_catalog_int(&raw["maxInputTokens"]) else {
            continue;
        };
        let Some(output) = positive_catalog_int(&raw["maxOutputTokens"]) else {
            continue;
        };
        let mut model = json!({"id":id,"name":raw["name"].as_str().filter(|s|!s.is_empty()).unwrap_or(id),"contextWindow":input,"maxTokens":output,"supportsImages":raw["disabledMultimodal"]!=true && raw["supportsImages"]==true,"reasoning":raw["reasoning"],"creditMultiplier":number(&raw["credits"])});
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
    Ok(models)
}
