use super::*;
use crate::webdav::recovery::{Attempt, AttemptState, Lease, Remote};
use chrono::{DateTime, Utc};

pub(super) const UNAVAILABLE: Failure = (
    "relay_login_coordination_unavailable",
    "Shared relay login coordination is unavailable",
);
pub(super) const WAITING: Failure = (
    "relay_login_waiting",
    "Waiting for another device to publish the relay session",
);
pub(super) const RETRY: Failure = (
    "relay_login_backoff",
    "The station recently rejected session recovery; try again later",
);

pub(super) struct SharedLogin {
    remote: Remote,
    identity: String,
    base: String,
    kind: String,
    username: String,
}

fn stamp(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str()?.parse().ok()
}

fn origin_key(base: &str) -> String {
    let mut url = reqwest::Url::parse(base).expect("validated station origin");
    if let Some(host) = url.host_str().filter(|s| s.ends_with('.')) {
        let host = host.trim_end_matches('.').to_owned();
        let _ = url.set_host(Some(&host));
    }
    url.as_str().trim_end_matches('/').to_owned()
}

pub(super) fn has_session(row: &Value) -> bool {
    row["remember_session"] != false
        && ["cookie", "access_token"]
            .iter()
            .any(|k| !text(&row["session"][k]).is_empty())
}

impl SharedLogin {
    pub(super) fn new(
        app: &Shared,
        base: &str,
        kind: &str,
        username: &str,
    ) -> Result<Option<Self>, Failure> {
        let Some(remote) = Remote::configured(&app.runtime).map_err(|_| UNAVAILABLE)? else {
            return Ok(None);
        };
        let base = origin_key(base);
        let username = username.trim().to_lowercase();
        if username.is_empty() {
            return Err(UNAVAILABLE);
        }
        let identity = format!("{base}\0{kind}\0{username}");
        Ok(Some(Self {
            remote,
            identity,
            base,
            kind: kind.into(),
            username,
        }))
    }

    fn matches(&self, doc: &Value, account: &Value) -> bool {
        if account["type"] != self.kind
            || text(&account["username"]).trim().to_lowercase() != self.username
        {
            return false;
        }
        let station = doc["stations"]
            .as_array()
            .and_then(|rows| rows.iter().find(|s| s["id"] == account["station_id"]));
        let base = station.map(|s| &s["origin"]).unwrap_or(&account["origin"]);
        origin(base).is_ok_and(|base| origin_key(&base) == self.base)
    }

    pub(super) async fn peer(
        &self,
        current: &Value,
        after: Option<DateTime<Utc>>,
    ) -> Result<Option<Value>, Failure> {
        let Some(doc) = self.remote.relay().await.map_err(|_| UNAVAILABLE)? else {
            return Ok(None);
        };
        let user_id = ident(&current["user_id"]);
        let matching = doc["accounts"]
            .as_array()
            .ok_or(UNAVAILABLE)?
            .iter()
            .filter(|a| self.matches(&doc, a) && has_session(a))
            .filter(|a| {
                !user_id
                    .as_ref()
                    .zip(ident(&a["user_id"]).as_ref())
                    .is_some_and(|(a, b)| a != b)
            })
            .filter_map(|a| Some((stamp(&a["session_issued_at"])?, a)))
            .filter(|(issued, _)| after.is_none_or(|after| *issued > after))
            .max_by_key(|(issued, _)| *issued);
        Ok(matching.map(|(_, row)| row.clone()))
    }

    pub(super) async fn acquire(&self) -> Result<Lease, Failure> {
        self.remote
            .acquire(&self.identity)
            .await
            .map_err(|_| UNAVAILABLE)?
            .ok_or(WAITING)
    }

    pub(super) async fn publish(
        &self,
        app: &Shared,
        account: &Value,
        station: &Value,
    ) -> Result<(), Failure> {
        if !has_session(account) {
            return Ok(());
        }
        self.remote
            .publish(&app.file, |doc| {
                anyhow::ensure!(
                    doc["version"] == 3 && doc["stations"].is_array() && doc["accounts"].is_array(),
                    "invalid relay store"
                );
                let id = &account["id"];
                let sid = &station["id"];
                let removed = |k: &str, id: &Value| {
                    doc[k]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|a| a["id"] == *id))
                };
                anyhow::ensure!(
                    !removed("removed_accounts", id) && !removed("removed_stations", sid),
                    "relay account removed remotely"
                );
                if let Some(index) = rows(doc, "accounts")
                    .iter()
                    .position(|a| self.matches(doc, a))
                {
                    let row = &mut doc["accounts"][index];
                    anyhow::ensure!(
                        !ident(&row["user_id"])
                            .zip(ident(&account["user_id"]))
                            .is_some_and(|(a, b)| a != b),
                        "relay account identity changed"
                    );
                    anyhow::ensure!(
                        row["remember_session"] != false,
                        "remote account does not remember sessions"
                    );
                    if stamp(&row["session_issued_at"]) <= stamp(&account["session_issued_at"]) {
                        copy_session(row, account);
                    }
                } else {
                    anyhow::ensure!(
                        !rows(doc, "accounts").iter().any(|a| a["id"] == *id),
                        "relay account moved remotely"
                    );
                    if let Some(existing) = rows(doc, "stations").iter().find(|s| s["id"] == *sid) {
                        anyhow::ensure!(
                            existing["type"] == self.kind
                                && origin(&existing["origin"])
                                    .is_ok_and(|s| origin_key(&s) == self.base),
                            "relay station moved remotely"
                        );
                    } else {
                        list(doc, "stations").push(station.clone());
                    }
                    let mut row = account.clone();
                    row["password"] = "".into();
                    row["remember_password"] = false.into();
                    list(doc, "accounts").push(row);
                }
                Ok(())
            })
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(())
    }

    pub(super) async fn discard_login_lease(&self) -> bool {
        self.remote.discard_login_lease(&self.identity).await
    }
}

pub(super) fn copy_session(dest: &mut Value, source: &Value) {
    for key in [
        "user_id",
        "session",
        "session_issued_at",
        "login_status",
        "login_observed_at",
        "auto_login_unconfirmed",
    ] {
        if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
            dest[key] = value.clone();
        }
    }
}

pub(super) fn issued(account: &Value) -> Option<DateTime<Utc>> {
    stamp(&account["session_issued_at"])
}

pub(super) fn retry_seconds(settings: &crate::runtime::Runtime) -> f64 {
    settings.seconds("YOUNG_ROUTER_RELAY_LOGIN_BACKOFF_SECONDS")
}

fn limit_seconds(settings: &crate::runtime::Runtime) -> f64 {
    let limit = settings.seconds("YOUNG_ROUTER_RELAY_SESSION_LIMIT_BACKOFF_SECONDS");
    if limit == 0.0 {
        retry_seconds(settings)
    } else {
        limit
    }
}

pub(super) fn session_limited(account: &Value, settings: &crate::runtime::Runtime) -> bool {
    stamp(&account["session_limit_at"]).is_some_and(|at| {
        issued(account).is_none_or(|issued| issued <= at)
            && Utc::now().signed_duration_since(at)
                < chrono::Duration::microseconds((limit_seconds(settings) * 1e6) as i64)
    })
}

pub(super) async fn begin(lease: &Lease, current: &Value) -> Result<DateTime<Utc>, Failure> {
    let now = Utc::now();
    if let Some(record) = lease.attempt().await.map_err(|_| UNAVAILABLE)?
        && record
            .retry_at
            .min(record.at.timestamp().saturating_add(86400))
            > now.timestamp()
        && issued(current).is_none_or(|issued| issued <= record.at)
    {
        return Err(match record.state {
            AttemptState::Pending => WAITING,
            AttemptState::SessionLimit => login::LIMIT,
            AttemptState::Retry => RETRY,
        });
    }
    let at = issued(current).map_or(now, |date| date.max(now));
    lease
        .record(&Attempt {
            at,
            state: AttemptState::Pending,
            retry_at: now.timestamp() + 240,
        })
        .await
        .map_err(|_| UNAVAILABLE)?;
    Ok(at)
}

pub(super) async fn rejected(
    lease: &Lease,
    at: DateTime<Utc>,
    failure: Failure,
    settings: &crate::runtime::Runtime,
) {
    let (state, seconds) = if failure == login::LIMIT {
        (AttemptState::SessionLimit, limit_seconds(settings))
    } else {
        (AttemptState::Retry, retry_seconds(settings))
    };
    let _ = lease
        .record(&Attempt {
            at,
            state,
            retry_at: Utc::now().timestamp().saturating_add(seconds.ceil() as i64),
        })
        .await;
}

pub(super) async fn continue_attempt(lease: &Lease, at: DateTime<Utc>) -> Result<(), Failure> {
    lease
        .record(&Attempt {
            at,
            state: AttemptState::Pending,
            retry_at: Utc::now().timestamp() + 240,
        })
        .await
        .map_err(|_| UNAVAILABLE)
}
