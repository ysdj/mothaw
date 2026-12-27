use super::*;

fn same_url(value: &Value, url: &str) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.trim().trim_end_matches('/') == url.trim().trim_end_matches('/'))
}

pub(super) fn managed(config: &Value, origin: &str, key: &str) -> bool {
    !origin.is_empty()
        && !key.is_empty()
        && config["gateway"]["enabled"] == true
        && same_url(&config["gateway"]["url"], origin)
        && config["gateway"]["wireProtocol"] == "openai"
        && config["gateway"]["apiKey"] == key
        && same_url(
            &config["models"]["listSource"],
            &format!("{origin}/v1/models?format=antigravity"),
        )
}

fn parse_config(text: &str) -> Value {
    if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(text).unwrap_or(Value::Null)
    }
}

pub(super) fn config_errors(text: &str) -> Vec<String> {
    validation_errors(&parse_config(text))
}

fn validation_errors(config: &Value) -> Vec<String> {
    if !config.is_object() {
        return vec!["Antigravity settings is not a JSON object".into()];
    }
    let mut errors = Vec::new();
    for (section, fields) in [
        ("gateway", &["enabled", "url", "apiKey", "wireProtocol"][..]),
        ("models", &["defaultModelId", "listSource", "list"][..]),
    ] {
        if config[section].is_null() {
            continue;
        }
        let Some(block) = config[section].as_object() else {
            errors.push(format!("Antigravity settings.{section} must be an object"));
            continue;
        };
        for &field in fields {
            let Some(value) = block.get(field) else {
                continue;
            };
            let (valid, expected) = match field {
                "enabled" => (value.is_boolean(), "true or false"),
                "list" => (value.is_array(), "an array"),
                _ => (value.is_string(), "text"),
            };
            if !valid {
                errors.push(format!(
                    "Antigravity settings.{section}.{field} must be {expected}"
                ));
            }
        }
    }
    errors
}

impl Documents {
    pub(super) fn antigravity_validation(&self, app: &App) -> Result<Value, Failure> {
        let raw = document_text(app, self, "antigravity", "config")?.unwrap_or_default();
        let mut errors = config_errors(&raw);
        if let Some(draft) = self
            .opened
            .get("antigravity.custom_models")
            .and_then(|doc| doc.draft.as_deref())
            && let Err(message) = crate::antigravity_bridge::parse(draft)
        {
            errors.push(message.to_string());
        }
        let issues: Vec<_> = errors.into_iter().map(|message| json!({
            "path":"antigravity", "code":"invalid_json", "message":message, "severity":"error"
        })).collect();
        Ok(json!({"valid":issues.is_empty(),"issues":issues}))
    }

    pub(super) fn clear_unowned_antigravity_restore(&self, app: &App) {
        let Some(text) = self
            .opened
            .get("antigravity.config")
            .and_then(|doc| doc.base.as_deref())
        else {
            return;
        };
        let config = parse_config(text);
        let origin = app
            .proxy_endpoint
            .lock()
            .unwrap()
            .trim_end_matches("/v1")
            .to_owned();
        if !same_url(&config["gateway"]["url"], &origin)
            || !local_api_key(&app.current().doc)
                .is_some_and(|key| config["gateway"]["apiKey"] == key)
        {
            let _ = fs::remove_file(app.runtime.join("antigravity-gateway.json"));
        }
    }

    pub(super) fn switch_antigravity(&mut self, app: &App, enabled: bool, rev: u64) -> Reply {
        if self.dirty("antigravity") {
            return Err((
                "unapplied_changes",
                "Apply or discard the Antigravity settings before switching the API",
            ));
        }
        let live = app.current();
        let origin = app
            .proxy_endpoint
            .lock()
            .unwrap()
            .trim_end_matches("/v1")
            .to_owned();
        let key = local_api_key(&live.doc);
        let path = app.home.join(".gemini/config/config.json");
        let original = disk(&path)?;
        let mut config = parse_config(original.as_deref().unwrap_or_default());
        let local =
            config["gateway"]["enabled"] == true && same_url(&config["gateway"]["url"], &origin);
        let native = app
            .home
            .join(".gemini/antigravity/native_catalog.on")
            .is_file();
        let listing = live.antigravity_native();
        let rows = listing["list"].as_array().ok_or(INVALID)?;
        if enabled {
            key.as_deref().ok_or(LOCAL_KEY_UNAVAILABLE)?;
            if rows.is_empty() {
                return Err((
                    "antigravity_catalog_unavailable",
                    "Young Router exposes no models for Antigravity",
                ));
            }
        }
        let install = enabled && rows.len() > 32;
        let gateway = enabled && !install;
        if gateway || local {
            if !config.is_object() {
                return Err(("domain_error", "Antigravity settings are not a JSON object"));
            }
            if self
                .opened
                .get("antigravity.config")
                .is_some_and(|doc| doc.base != original)
            {
                return Err(CONFLICT);
            }
        }
        if native && !install {
            let status = crate::antigravity_runtime::remove_native(&app.home).map_err(|_| {
                (
                    "antigravity_bridge_failed",
                    "The Antigravity native bridge could not be removed",
                )
            })?;
            *app.antigravity_bridge.lock().unwrap() = status;
            self.opened.remove("antigravity.custom_models");
        }
        if gateway || local {
            let stash_path = app.runtime.join("antigravity-gateway.json");
            let stash =
                disk(&stash_path)?.and_then(|text| serde_json::from_str::<Value>(&text).ok());
            let saved = stash
                .as_ref()
                .and_then(|state| state.get("config"))
                .filter(|v| v.is_object());
            let ours = same_url(&config["gateway"]["url"], &origin)
                && key
                    .as_deref()
                    .is_some_and(|k| config["gateway"]["apiKey"] == k);
            let mut remember = None;
            let mut delete = false;
            if gateway {
                if !ours && saved.is_none() {
                    remember = Some(json!({"config":{
                        "existed":original.is_some(), "gateway":config["gateway"].as_object(), "models":config["models"].as_object()
                    }}));
                }
                for section in ["gateway", "models"] {
                    if !ours || !config[section].is_object() {
                        config[section] = json!({});
                    }
                }
                config["gateway"]["enabled"] = true.into();
                config["gateway"]["url"] = json!(origin);
                config["gateway"]["apiKey"] = json!(key);
                config["gateway"]["wireProtocol"] = "openai".into();
                config["models"].as_object_mut().unwrap().remove("list");
                config["models"]["defaultModelId"] = preferred_model(&live, rows, "").into();
                config["models"]["listSource"] =
                    format!("{origin}/v1/models?format=antigravity").into();
            } else if let Some(previous) = saved {
                for section in ["gateway", "models"] {
                    if previous[section].is_null() {
                        config.as_object_mut().unwrap().remove(section);
                    } else {
                        config[section] = previous[section].clone();
                    }
                }
                delete = previous["existed"] == false && config.as_object().unwrap().is_empty();
            } else if ours {
                config.as_object_mut().unwrap().remove("gateway");
                config.as_object_mut().unwrap().remove("models");
            }
            if !validation_errors(&config).is_empty() {
                return Err(INVALID);
            }
            if delete {
                fs::remove_file(&path).map_err(|_| IO)?;
            } else if gateway || saved.is_some() || ours {
                let next = serde_json::to_string_pretty(&config).map_err(|_| INVALID)? + "\n";
                save(&path, &next).map_err(|_| IO)?;
            }
            if let Some(state) = remember {
                let _ = save(&stash_path, &state.to_string());
            } else if !gateway && saved.is_some() {
                let _ = fs::remove_file(&stash_path);
            }
            self.opened.remove("antigravity.config");
        }
        if install {
            let status = crate::antigravity_runtime::install_native(
                &app.home,
                &listing,
                &origin,
                key.as_deref().ok_or(LOCAL_KEY_UNAVAILABLE)?,
            )
            .map_err(|_| {
                (
                    "antigravity_catalog_unavailable",
                    "The Antigravity native catalog bridge could not be installed",
                )
            })?;
            *app.antigravity_bridge.lock().unwrap() = status;
            self.opened.remove("antigravity.custom_models");
        }
        let mut result = self.antigravity_snapshot(app, rev + 1);
        result["applied"] = true.into();
        result["enabled"] = enabled.into();
        result["staged"] = false.into();
        Ok((result, true))
    }

    pub(crate) fn antigravity_snapshot(&self, app: &App, revision: u64) -> Value {
        let path = app.home.join(".gemini/config/config.json");
        let opened = self.opened.get("antigravity.config");
        let saved = match opened {
            Some(doc) => doc.base.clone(),
            None => fs::read_to_string(&path).ok(),
        };
        let raw = parse_config(saved.as_deref().unwrap_or_default());
        let draft = opened
            .and_then(|doc| doc.draft.as_deref())
            .map(parse_config);
        let config = draft.as_ref().unwrap_or(&raw);
        let errors = validation_errors(config);
        let gateway = &config["gateway"];
        let mut warnings = Vec::new();
        if errors.is_empty()
            && gateway["enabled"] == true
            && gateway["url"].as_str().unwrap_or_default().is_empty()
        {
            warnings.push("Antigravity gateway is enabled but has no URL");
        }
        let origin = app
            .proxy_endpoint
            .lock()
            .unwrap()
            .trim_end_matches("/v1")
            .to_owned();
        let live = app.current();
        let mode = if managed(&raw, &origin, &live.key) {
            "gateway"
        } else if app
            .home
            .join(".gemini/antigravity/native_catalog.on")
            .is_file()
        {
            "native"
        } else {
            "off"
        };
        let overflow = if mode == "gateway" {
            live.antigravity_native()["list"]
                .as_array()
                .map_or(0, Vec::len)
        } else {
            0
        };
        json!({
            "domain":"antigravity", "revision":revision, "available":true,
            "client_available":crate::antigravity_runtime::client_available(&app.home),
            "api_mode": mode,
            "bridge_service": if mode == "native" {app.antigravity_bridge.lock().unwrap().service.clone()} else {"unknown".to_owned()},
            "default_model":config["models"]["defaultModelId"].as_str().unwrap_or_default(),
            "config_exists":saved.is_some(),
            "custom_models_exists":crate::antigravity_bridge::data_path(&app.home).is_file(),
            "gateway_enabled":gateway["enabled"] == true,
            "gateway_url": if same_url(&gateway["url"], &origin) {origin.as_str()} else {""},
            "gateway_catalog_overflow": if overflow > 32 {overflow} else {0},
            "list_source":config["models"]["listSource"].as_str().unwrap_or_default(),
            "raw_editor_available":true, "validation_errors":errors, "warnings":warnings
        })
    }
}

pub(super) fn preferred_model<'a>(
    config: &crate::config::Config,
    rows: &'a [Value],
    selected: &str,
) -> &'a str {
    fn base<'b>(config: &crate::config::Config, id: &'b str) -> &'b str {
        config.split_effort(id).map_or(id, |(name, _)| name)
    }
    let ids = rows.iter().filter_map(|row| row["modelId"].as_str());
    if let Some(current) = ids.clone().find(|id| *id == selected) {
        return current;
    }
    let target = ids
        .clone()
        .find(|id| base(config, id) == base(config, selected))
        .or_else(|| ids.clone().next())
        .unwrap_or_default();
    let medium = format!("{}:medium", base(config, target));
    ids.into_iter()
        .find(|id| *id == medium && base(config, id) == base(config, target))
        .unwrap_or(target)
}
