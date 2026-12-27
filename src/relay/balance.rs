use crate::{
    Shared,
    config::{Config, Route, text},
};
use serde_json::Value;
use std::{fs, time::Duration};

fn fresh_empty(credits: &Value, observed: &Value, interval: Duration) -> bool {
    if credits.as_f64().is_none_or(|n| !n.is_finite() || n > 0.) {
        return false;
    }
    let Some(at) = observed
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    else {
        return false;
    };
    let age = chrono::Utc::now().signed_duration_since(at.with_timezone(&chrono::Utc));
    age >= chrono::Duration::zero()
        && age < chrono::Duration::from_std(interval).expect("bounded interval")
}
fn read(path: &std::path::Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

pub struct Gate {
    relay: Value,
    managed: Value,
    interval: Duration,
}
impl Gate {
    pub fn load(app: &Shared) -> Self {
        Self {
            relay: read(&crate::relay::data_path(&app.file, "relay-accounts.json")),
            managed: Value::Object(crate::account_credits::read_observations(&app.file)),
            interval: app.settings.interval(0),
        }
    }
    pub fn blocks(&self, cfg: &Config, route: &Route) -> bool {
        let provider = route.info["provider"].as_str().unwrap_or_default();
        let record = &cfg.doc["providers"][provider];
        let follows_free = text(&route.info["x-young-router-order-mode"]) == "relay_multiplier"
            && route.info["order"]
                .as_f64()
                .or_else(|| text(&route.info["order"]).parse::<f64>().ok())
                .is_some_and(|value| value == 0.);
        if follows_free {
            return false;
        }
        let slot = route.info["x-young-router-provider-key-id"]
            .as_str()
            .and_then(|id| {
                record["x-young-router-relay-keys"]["slots"]
                    .as_array()?
                    .iter()
                    .find(|slot| slot["id"] == id && slot["source"]["kind"] == "relay")
            });
        let mut relay_blocked = false;
        if let Some(source) = slot.map(|s| &s["source"]) {
            let account = self.relay["accounts"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"] == source["account_id"]));
            if let Some(account) = account {
                let resource = account["resources"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| row["id"] == source["resource_id"]));
                let group = resource.and_then(|r| {
                    account["groups"]
                        .as_array()?
                        .iter()
                        .find(|g| g["id"] == r["group_id"])
                });
                if group
                    .and_then(|g| g["multiplier"].as_f64())
                    .is_some_and(|rate| rate == 0.)
                {
                    return false;
                }
                relay_blocked = fresh_empty(
                    &account["balance"],
                    &account["balance_observed_at"],
                    self.interval,
                );
            }
        }
        let Some(kind) = record["x-young-router-provider-auth"]["kind"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        else {
            return relay_blocked;
        };
        let Some(accounts) = self.managed.as_object() else {
            return relay_blocked;
        };
        for account in accounts.values() {
            if text(&account["auth_kind"]) != kind
                || text(&account["state"]) != "signed-in"
                || account["credits"]["unlimited"] == true
            {
                continue;
            }
            if !fresh_empty(
                &account["credits"]["total"],
                &account["credits_observed_at"],
                self.interval,
            ) {
                continue;
            }
            let model = &route.gate_model;
            if account["rates"][model]
                .as_f64()
                .is_some_and(|rate| rate == 0.)
            {
                return false;
            }
            return true;
        }
        relay_blocked
    }
}
