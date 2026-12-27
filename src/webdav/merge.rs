use super::Documents;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

fn value_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            left == right || left.as_f64() == right.as_f64()
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| value_equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|other| value_equal(value, other))
                })
        }
        _ => left == right,
    }
}

#[derive(Clone)]
struct Change {
    start: usize,
    end: usize,
    replacement: Vec<Value>,
}

fn sequence_key(value: &Value) -> String {
    super::canonical_json(value).unwrap_or_else(|_| value.to_string())
}

fn matching_blocks(
    base: &[String],
    side: &[String],
    base_offset: usize,
    side_offset: usize,
    out: &mut Vec<(usize, usize, usize)>,
) {
    if base.is_empty() || side.is_empty() {
        return;
    }
    if base == side {
        out.push((base_offset, side_offset, base.len()));
        return;
    }
    let mut previous = vec![0usize; side.len() + 1];
    let mut current = vec![0usize; side.len() + 1];
    let mut best = (0usize, 0usize, 0usize);
    for (index, value) in base.iter().enumerate() {
        current.fill(0);
        for (other_index, other) in side.iter().enumerate() {
            if value == other {
                let length = previous[other_index] + 1;
                current[other_index + 1] = length;
                if length > best.2 {
                    best = (index + 1 - length, other_index + 1 - length, length);
                }
            }
        }
        std::mem::swap(&mut previous, &mut current);
    }
    if best.2 == 0 {
        return;
    }
    let (base_start, side_start, length) = best;
    matching_blocks(
        &base[..base_start],
        &side[..side_start],
        base_offset,
        side_offset,
        out,
    );
    out.push((base_offset + base_start, side_offset + side_start, length));
    matching_blocks(
        &base[base_start + length..],
        &side[side_start + length..],
        base_offset + base_start + length,
        side_offset + side_start + length,
        out,
    );
}

fn changes(base: &[Value], side: &[Value]) -> Vec<Change> {
    let base_keys: Vec<String> = base.iter().map(sequence_key).collect();
    let side_keys: Vec<String> = side.iter().map(sequence_key).collect();
    let mut blocks = Vec::new();
    matching_blocks(&base_keys, &side_keys, 0, 0, &mut blocks);
    let mut result = Vec::new();
    let mut base_position = 0;
    let mut side_position = 0;
    for (base_start, side_start, length) in blocks {
        if base_position < base_start || side_position < side_start {
            result.push(Change {
                start: base_position,
                end: base_start,
                replacement: side[side_position..side_start].to_vec(),
            });
        }
        base_position = base_start + length;
        side_position = side_start + length;
    }
    if base_position < base.len() || side_position < side.len() {
        result.push(Change {
            start: base_position,
            end: base.len(),
            replacement: side[side_position..].to_vec(),
        });
    }
    result
}

fn clusters(changes: &[Change]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = changes
        .iter()
        .map(|change| (change.start, change.end))
        .collect();
    spans.sort();
    let mut result: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        if let Some((previous_start, previous_end)) = result.last_mut()
            && (start < *previous_end || start == *previous_start)
        {
            *previous_end = (*previous_end).max(end);
            continue;
        }
        result.push((start, end));
    }
    result
}

fn side_span(base: &[Value], changes: &[Change], start: usize, end: usize) -> Vec<Value> {
    let mut span = Vec::new();
    let mut position = start;
    for change in changes {
        let inside = if change.start == change.end {
            start <= change.start && (change.start < end || (start == end && change.start == start))
        } else {
            change.start >= start && change.end <= end
        };
        if !inside {
            continue;
        }
        if change.start > position {
            span.extend_from_slice(&base[position..change.start]);
        }
        span.extend(change.replacement.iter().cloned());
        position = position.max(change.end);
    }
    if position < end {
        span.extend_from_slice(&base[position..end]);
    }
    span
}

fn slice_equal(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| value_equal(left, right))
}

fn merge_sequence(base: &[Value], ours: &[Value], theirs: &[Value]) -> Result<Value> {
    let ours_changes = changes(base, ours);
    let theirs_changes = changes(base, theirs);
    let mut merged = Vec::new();
    let mut position = 0;
    for (start, end) in clusters(&[ours_changes.clone(), theirs_changes.clone()].concat()) {
        if start < position {
            bail!("conflicting sequence edits");
        }
        merged.extend_from_slice(&base[position..start]);
        let ours_span = side_span(base, &ours_changes, start, end);
        let theirs_span = side_span(base, &theirs_changes, start, end);
        let ancestor_span = &base[start..end];
        if slice_equal(&ours_span, &theirs_span) {
            merged.extend(ours_span);
        } else if slice_equal(&ours_span, ancestor_span) {
            merged.extend(theirs_span);
        } else if slice_equal(&theirs_span, ancestor_span) {
            merged.extend(ours_span);
        } else if start == end {
            merged.extend(ours_span);
            merged.extend(theirs_span);
        } else {
            bail!("conflicting sequence edits");
        }
        position = end;
    }
    merged.extend_from_slice(&base[position..]);
    Ok(Value::Array(merged))
}

fn row_identity(row: &Value) -> Option<(&'static str, String)> {
    if let Some(identifier) = row
        .get("model_info")
        .and_then(Value::as_object)
        .and_then(|info| info.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Some(("model_info.id", identifier.to_owned()));
    }
    for key in ["id", "name"] {
        if let Some(value) = row
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            return Some((key, value.to_owned()));
        }
    }
    None
}

fn shared_identity(base: &[Value], ours: &[Value], theirs: &[Value]) -> Option<&'static str> {
    let mut key = None;
    for rows in [base, ours, theirs] {
        let mut seen = BTreeSet::new();
        for row in rows {
            let (name, value) = row_identity(row)?;
            if let Some(existing) = key {
                if existing != name {
                    return None;
                }
            } else {
                key = Some(name);
            }
            if !seen.insert(value) {
                return None;
            }
        }
    }
    key
}

fn rows_by_identity(rows: &[Value]) -> (Vec<String>, BTreeMap<String, Value>) {
    let mut order = Vec::new();
    let mut indexed = BTreeMap::new();
    for row in rows {
        if let Some((_, identity)) = row_identity(row) {
            if !indexed.contains_key(&identity) {
                order.push(identity.clone());
            }
            indexed.insert(identity, row.clone());
        }
    }
    (order, indexed)
}

fn merge_rows(base: &[Value], ours: &[Value], theirs: &[Value]) -> Result<Value> {
    let (base_order, base_rows) = rows_by_identity(base);
    let (our_order, our_rows) = rows_by_identity(ours);
    let (their_order, their_rows) = rows_by_identity(theirs);
    let mut order = base_order;
    order.extend(
        our_order
            .into_iter()
            .filter(|name| !base_rows.contains_key(name)),
    );
    order.extend(
        their_order
            .into_iter()
            .filter(|name| !base_rows.contains_key(name) && !our_rows.contains_key(name)),
    );
    let mut merged = Vec::new();
    for name in order {
        if let Some(row) = merge_value(
            base_rows.get(&name),
            our_rows.get(&name),
            their_rows.get(&name),
        )? {
            merged.push(row);
        }
    }
    Ok(Value::Array(merged))
}

fn merge_list(base: Option<&Value>, ours: &Value, theirs: &Value) -> Result<Value> {
    let ancestor = base
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ours = ours.as_array().context("conflicting sequence edits")?;
    let theirs = theirs.as_array().context("conflicting sequence edits")?;
    if shared_identity(ancestor, ours, theirs).is_some() {
        merge_rows(ancestor, ours, theirs)
    } else {
        merge_sequence(ancestor, ours, theirs)
    }
}

fn merge_mapping(base: Option<&Value>, ours: &Value, theirs: &Value) -> Result<Value> {
    let ancestor = base.and_then(Value::as_object);
    let ours = ours.as_object().context("conflicting mapping edits")?;
    let theirs = theirs.as_object().context("conflicting mapping edits")?;
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    for object in [ancestor, Some(ours), Some(theirs)].into_iter().flatten() {
        for key in object.keys() {
            if seen.insert(key.clone()) {
                order.push(key.clone());
            }
        }
    }
    let mut merged = Map::new();
    for key in order {
        if key == "route_key" {
            if let Some(value) = ours.get(&key).or_else(|| theirs.get(&key)) {
                merged.insert(key, value.clone());
            }
            continue;
        }
        if let Some(value) = merge_value(
            ancestor.and_then(|object| object.get(&key)),
            ours.get(&key),
            theirs.get(&key),
        )? {
            merged.insert(key, value);
        }
    }
    Ok(Value::Object(merged))
}

// Missing keys are deletions. An explicit YAML null is still a value.
fn merge_value(
    base: Option<&Value>,
    local: Option<&Value>,
    remote: Option<&Value>,
) -> Result<Option<Value>> {
    match (base, local, remote) {
        (None, None, None) => Ok(None),
        (None, None, Some(remote)) => Ok(Some(remote.clone())),
        (None, Some(local), None) => Ok(Some(local.clone())),
        (None, Some(local), Some(remote)) => {
            if value_equal(local, remote) {
                Ok(Some(local.clone()))
            } else if local.is_object() && remote.is_object() {
                merge_mapping(None, local, remote).map(Some)
            } else if local.is_array() && remote.is_array() {
                merge_list(None, local, remote).map(Some)
            } else {
                bail!("conflicting edits")
            }
        }
        (Some(_), None, None) => Ok(None),
        (Some(base), None, Some(remote)) => {
            if value_equal(remote, base) {
                Ok(None)
            } else {
                bail!("conflicting removal")
            }
        }
        (Some(base), Some(local), None) => {
            if value_equal(local, base) {
                Ok(None)
            } else {
                bail!("conflicting removal")
            }
        }
        (Some(base), Some(local), Some(remote)) => {
            if value_equal(local, remote) {
                Ok(Some(local.clone()))
            } else if value_equal(local, base) {
                Ok(Some(remote.clone()))
            } else if value_equal(remote, base) {
                Ok(Some(local.clone()))
            } else if local.is_object() && remote.is_object() {
                merge_mapping(Some(base), local, remote).map(Some)
            } else if local.is_array() && remote.is_array() {
                merge_list(Some(base), local, remote).map(Some)
            } else {
                bail!("conflicting edits")
            }
        }
    }
}
fn parse(name: &str, d: &Documents) -> Result<Option<Value>> {
    d.get(name)
        .map(|s| -> Result<Value> {
            if name.ends_with("json") {
                Ok(serde_json::from_str(s)?)
            } else {
                Ok(serde_yaml::from_str(s)?)
            }
        })
        .transpose()
}
fn same_content(name: &str, left: Option<&String>, right: Option<&String>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            super::content_digest(name, left) == super::content_digest(name, right)
        }
        _ => false,
    }
}
pub fn merge(base: &Documents, local: &Documents, remote: &Documents) -> Result<Documents> {
    let mut result = Documents::new();
    for name in super::NAMES {
        let base_raw = base.get(name);
        let local_raw = local.get(name);
        let remote_raw = remote.get(name);
        if same_content(name, local_raw, remote_raw) {
            if let Some(raw) = local_raw {
                result.insert(name.into(), raw.to_owned());
            }
            continue;
        }
        if same_content(name, local_raw, base_raw) {
            if let Some(raw) = remote_raw {
                result.insert(name.into(), raw.to_owned());
            }
            continue;
        }
        if same_content(name, remote_raw, base_raw) {
            if let Some(raw) = local_raw {
                result.insert(name.into(), raw.to_owned());
            }
            continue;
        }
        let (Some(_), Some(remote_raw)) = (local_raw, remote_raw) else {
            bail!("conflicting removal of {name}")
        };
        if name == super::NAMES[2] {
            let local_value = parse(name, local)?.context("missing relay store")?;
            let remote_value = parse(name, remote)?.context("missing relay store")?;
            let merged = relay(Some(&local_value), Some(&remote_value))?
                .context("missing merged relay store")?;
            let data = if merged == remote_value {
                remote_raw.to_owned()
            } else {
                serde_json::to_string_pretty(&merged)?
            };
            result.insert(name.into(), data);
        } else {
            let base_value = match base_raw {
                Some(_) => parse(name, base)?.context("missing base document")?,
                None => serde_json::json!({}),
            };
            let local_value = parse(name, local)?.context("missing local document")?;
            let remote_value = parse(name, remote)?.context("missing remote document")?;
            let mut merged =
                merge_value(Some(&base_value), Some(&local_value), Some(&remote_value))?
                    .context("conflicting document edits")?;
            ensure!(merged.is_object(), "merged document must be a mapping");
            if name == super::NAMES[0] {
                crate::providers::rebuild_route_keys(&mut merged);
            }
            result.insert(name.into(), serde_yaml::to_string(&merged)?);
        }
    }
    super::summary(&result)?;
    Ok(result)
}
const READINGS: &[&str] = &[
    "balance",
    "balance_observed_at",
    "groups",
    "last_updated_at",
    "resource_error",
    "resource_keys",
    "resource_status",
    "resources",
    "station_resource_groups",
    "station_resource_names",
];
const LOGIN: &[&str] = &[
    "login_status",
    "login_observed_at",
    "session",
    "session_issued_at",
    "session_limit_at",
    "user_id",
    "auto_login_unconfirmed",
];
fn stamp(v: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()
}
fn rows<'a>(doc: &'a Value, k: &str) -> impl Iterator<Item = &'a Value> {
    doc[k]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["id"].as_str().is_some_and(|id| !id.is_empty()))
}
fn target<'a>(a: &'a Value, doc: &'a Value) -> (&'a Value, &'a Value) {
    let station = rows(doc, "stations")
        .find(|v| v["id"] == a["station_id"])
        .unwrap_or(&Value::Null);
    (
        station
            .get("origin")
            .or_else(|| station.get("base_url"))
            .unwrap_or(&a["origin"]),
        station
            .get("type")
            .or_else(|| station.get("station_type"))
            .unwrap_or(&a["type"]),
    )
}
fn login_time(
    a: &Value,
) -> (
    Option<chrono::DateTime<chrono::FixedOffset>>,
    Option<chrono::DateTime<chrono::FixedOffset>>,
) {
    (
        stamp(&a["session_issued_at"]),
        match a["login_status"].as_str() {
            Some("signed_in" | "signed_out" | "expired") => stamp(&a["login_observed_at"]),
            _ => None,
        },
    )
}
fn station_user(v: &Value) -> Option<String> {
    match v {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
fn readings(local: &Value, incoming: &Value, l: &Value, r: &Value) -> Value {
    let mut out = incoming.clone();
    if ["station_id", "type", "username"]
        .iter()
        .any(|k| local[*k] != incoming[*k])
        || target(local, l) != target(incoming, r)
        || station_user(&local["user_id"])
            .zip(station_user(&incoming["user_id"]))
            .is_some_and(|(a, b)| a != b)
    {
        return out;
    }
    for &k in READINGS {
        if let Some(v) = local.get(k) {
            out[k] = v.clone()
        } else if matches!(k, "balance" | "balance_observed_at")
            && (local.get("balance").is_some() || local.get("balance_observed_at").is_some())
        {
            out.as_object_mut().unwrap().remove(k);
        }
    }
    if incoming["remember_session"] != false && login_time(local) > login_time(incoming) {
        for &k in LOGIN {
            if let Some(v) = local.get(k) {
                out[k] = v.clone()
            } else {
                out.as_object_mut().unwrap().remove(k);
            }
        }
    }
    out
}
fn relay(local: Option<&Value>, remote: Option<&Value>) -> Result<Option<Value>> {
    let (Some(l), Some(r)) = (local, remote) else {
        return Ok(local.or(remote).cloned());
    };
    ensure!(l.is_object() && r.is_object(), "invalid relay store");
    let mut out = r.clone();
    let tombstones = |k: &str| {
        let mut map = std::collections::BTreeMap::<String, Value>::new();
        for v in rows(r, k).chain(rows(l, k)) {
            let id = v["id"].as_str().unwrap();
            if map
                .get(id)
                .is_none_or(|old| stamp(&old["removed_at"]) < stamp(&v["removed_at"]))
            {
                map.insert(id.into(), v.clone());
            }
        }
        map
    };
    let stations = tombstones("removed_stations");
    let accounts = tombstones("removed_accounts");
    let removed = |a: &Value| {
        accounts.contains_key(a["id"].as_str().unwrap())
            || a["station_id"]
                .as_str()
                .is_some_and(|id| stations.contains_key(id))
    };
    let mut merged = vec![];
    for a in rows(r, "accounts").filter(|a| !removed(a)) {
        merged.push(
            if let Some(old) = rows(l, "accounts").find(|old| old["id"] == a["id"] && !removed(old))
            {
                readings(old, a, l, r)
            } else {
                a.clone()
            },
        );
    }
    for a in rows(l, "accounts")
        .filter(|a| !removed(a) && !rows(r, "accounts").any(|b| a["id"] == b["id"]))
    {
        let mut row = a.clone();
        let new = target(a, r);
        if rows(r, "stations").any(|v| v["id"] == a["station_id"]) && target(a, l) != new {
            for &k in READINGS.iter().chain(LOGIN).chain([&"password"]) {
                row.as_object_mut().unwrap().remove(k);
            }
            row["origin"] = new.0.clone();
            row["type"] = new.1.clone();
        }
        merged.push(row)
    }
    let mut kept = vec![];
    for v in rows(r, "stations").chain(rows(l, "stations")) {
        let id = &v["id"];
        if stations.contains_key(id.as_str().unwrap())
            || kept.iter().any(|s: &Value| s["id"] == *id)
        {
            continue;
        }
        if merged.iter().any(|a| a["station_id"] == *id)
            || rows(r, "stations").any(|s| s["id"] == *id)
                && !rows(l, "accounts")
                    .chain(rows(r, "accounts"))
                    .any(|a| a["station_id"] == *id)
        {
            kept.push(v.clone())
        }
    }
    let mut cleanup = vec![];
    for c in [l, r].into_iter().flat_map(|d| {
        d["pending_credential_cleanups"]
            .as_array()
            .into_iter()
            .flatten()
    }) {
        let id = &c["account_id"];
        let live = merged.iter().any(|a| a["id"] == *id);
        if !id.is_string()
            || if c["kind"] == "credentials" {
                live
            } else {
                !live || rows(r, "accounts").any(|a| a["id"] == *id)
            }
        {
            continue;
        }
        if !cleanup
            .iter()
            .any(|v: &Value| v["account_id"] == *id && v["kind"] == c["kind"])
        {
            cleanup.push(c.clone())
        }
    }
    for (key, list) in [
        ("accounts", merged),
        ("stations", kept),
        ("pending_credential_cleanups", cleanup),
        ("removed_accounts", accounts.into_values().collect()),
        ("removed_stations", stations.into_values().collect()),
    ] {
        if !list.is_empty() || r.get(key).is_some() {
            out[key] = Value::Array(list)
        }
    }
    Ok(Some(out))
}
pub fn pull(l: &Documents, r: &Documents) -> Result<Documents> {
    let mut next = r.clone();
    let name = super::NAMES[2];
    if !r.contains_key(name) {
        if let Some(raw) = l.get(name) {
            next.insert(name.into(), raw.clone());
        }
        return Ok(next);
    }
    let local = parse(name, l).ok().flatten().filter(Value::is_object);
    let remote = parse(name, r)?;
    if let Some(v) = relay(local.as_ref(), remote.as_ref())?
        && Some(&v) != remote.as_ref()
    {
        next.insert(name.into(), serde_json::to_string_pretty(&v)?);
    }
    Ok(next)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn no_transfer_to_moved_station() {
        let l = json!({"stations":[{"id":"s","origin":"https://first.example"}],"accounts":[{"id":"a","station_id":"s","session":"private","balance":9,"password":"private"},{"id":"b","station_id":"s","session":"private"}]});
        let r = json!({"stations":[{"id":"s","origin":"https://second.example"}],"accounts":[{"id":"b","station_id":"s"}]});
        let out = relay(Some(&l), Some(&r)).unwrap().unwrap();
        assert!(!out.to_string().contains("private"));
        assert_eq!(out["accounts"][1]["origin"], "https://second.example");
    }
    #[test]
    fn issued_session_wins_over_later_observation_on_both_peers() {
        let old = json!({"accounts":[{"id":"a","username":"fixture","user_id":7,"login_status":"expired","session_issued_at":"2026-01-01T08:00:00Z","login_observed_at":"2026-01-01T13:00:00Z","session":{"access_token":"old"}}]});
        let new = json!({"accounts":[{"id":"a","username":"fixture","user_id":"7","login_status":"signed_in","session_issued_at":"2026-01-01T10:00:00Z","login_observed_at":"2026-01-01T10:00:00Z","session":{"access_token":"rotated"}}]});
        for (l, r) in [(&old, &new), (&new, &old)] {
            let result = relay(Some(l), Some(r)).unwrap().unwrap();
            let a = &result["accounts"][0];
            assert_eq!(a["session"]["access_token"], "rotated");
            assert_eq!(a["login_status"], "signed_in");
            assert_eq!(a["session_issued_at"], "2026-01-01T10:00:00Z");
        }
        let mut other = old;
        other["accounts"][0]["user_id"] = 8.into();
        let result = relay(Some(&new), Some(&other)).unwrap().unwrap();
        assert_eq!(result["accounts"][0]["session"]["access_token"], "old");
    }
    #[test]
    fn deletions_win_and_observations_stay_paired() {
        let l = json!({"removed_accounts":[{"id":"gone"}],"accounts":[{"id":"a","balance":7,"session_issued_at":"2026-01-01T05:00:00-05:00","session":"new"}]});
        let r = json!({"accounts":[{"id":"gone"},{"id":"a","balance":2,"balance_observed_at":"yesterday","session_issued_at":"2026-01-01T08:00:00Z","session":"old","label":"renamed"}]});
        let out = relay(Some(&l), Some(&r)).unwrap().unwrap();
        let a = &out["accounts"][0];
        assert_eq!(a["session"], "new");
        assert_eq!(a["label"], "renamed");
        assert_eq!(a["balance"], 7);
        assert!(a.get("balance_observed_at").is_none());
        assert_eq!(out["accounts"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn disjoint_sequence_insertions_keep_both_sides() {
        let base = json!({"groups":["default-chat","second-chat"]});
        let ours = json!({"groups":["default-chat","second-chat","added-here"]});
        let theirs = json!({"groups":["default-chat","second-chat","added-there"]});
        let merged = merge_value(Some(&base), Some(&ours), Some(&theirs))
            .unwrap()
            .unwrap();
        assert_eq!(
            merged["groups"],
            json!(["default-chat", "second-chat", "added-here", "added-there"])
        );
    }

    #[test]
    fn rows_merge_by_deployment_identity_in_ancestor_then_added_order() {
        let row = |id: &str, name: &str| json!({"model_name":name,"model_info":{"id":id}});
        let base = json!({"model_list":[row("00000001","first"),row("00000002","second")]});
        let ours = json!({"model_list":[row("00000001","first"),row("00000002","second"),row("0000aaaa","here")]});
        let theirs = json!({"model_list":[row("00000001","first"),row("00000002","second"),row("0000bbbb","there")]});
        let merged = merge_value(Some(&base), Some(&ours), Some(&theirs))
            .unwrap()
            .unwrap();
        let names: Vec<&str> = merged["model_list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["model_name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["first", "second", "here", "there"]);
    }

    #[test]
    fn route_notes_merge_on_different_rows_and_collide_on_one_field() {
        let row = |id: &str, note: Option<&str>| {
            let mut model_info = json!({"id": id});
            if let Some(note) = note {
                model_info["x-young-router-note"] = json!(note);
            }
            json!({"model_info": model_info})
        };
        let base = json!({"model_list":[row("1",None),row("2",None)]});
        let ours = json!({"model_list":[row("1",Some("here")),row("2",None)]});
        let theirs = json!({"model_list":[row("1",None),row("2",Some("there"))]});
        let merged = merge_value(Some(&base), Some(&ours), Some(&theirs))
            .unwrap()
            .unwrap();
        assert_eq!(
            merged["model_list"][0]["model_info"]["x-young-router-note"],
            "here"
        );
        assert_eq!(
            merged["model_list"][1]["model_info"]["x-young-router-note"],
            "there"
        );

        let conflict = json!({"model_list":[row("1",Some("there")),row("2",None)]});
        assert!(merge_value(Some(&base), Some(&ours), Some(&conflict)).is_err());

        let removed = json!({"model_list":[row("2",None)]});
        let untouched = json!({"model_list":[row("2",None)]});
        let removed_here = merge_value(Some(&base), Some(&removed), Some(&untouched))
            .unwrap()
            .unwrap();
        assert_eq!(removed_here["model_list"].as_array().unwrap().len(), 1);
        let edited_there = json!({"model_list":[row("1",Some("changed")),row("2",None)]});
        assert!(merge_value(Some(&base), Some(&removed), Some(&edited_there)).is_err());
    }

    #[test]
    fn booleans_do_not_equal_numbers_and_removal_conflicts_with_an_edit() {
        assert!(merge_value(Some(&json!(true)), Some(&json!(false)), Some(&json!(1))).is_err());
        assert!(merge_value(Some(&json!("old")), Some(&json!("edited")), None).is_err());
        assert_eq!(
            merge_value(Some(&json!("old")), Some(&json!("old")), None).unwrap(),
            None
        );
    }

    #[test]
    fn pull_preserves_local_relay_bytes_when_the_remote_omits_them() {
        let local = Documents::from([(
            super::super::NAMES[2].into(),
            "{\"version\":3,\"stations\":[],\"accounts\":[],\"pending_credential_cleanups\":[]}"
                .into(),
        )]);
        let remote = Documents::from([(super::super::NAMES[0].into(), "model_list: []\n".into())]);
        let pulled = pull(&local, &remote).unwrap();
        assert_eq!(
            pulled[super::super::NAMES[2]],
            local[super::super::NAMES[2]]
        );
    }

    #[test]
    fn pull_uses_remote_relay_when_the_local_relay_is_invalid() {
        let local = Documents::from([(super::super::NAMES[2].into(), "not valid json".into())]);
        let remote = Documents::from([(
            super::super::NAMES[2].into(),
            "{\"version\":3,\"stations\":[],\"accounts\":[],\"pending_credential_cleanups\":[]}"
                .into(),
        )]);
        let pulled = pull(&local, &remote).unwrap();
        assert_eq!(
            pulled[super::super::NAMES[2]],
            remote[super::super::NAMES[2]]
        );
    }

    #[test]
    fn pull_uses_remote_relay_when_the_local_relay_is_not_an_object() {
        let remote_bytes =
            "{\"version\":3,\"stations\":[],\"accounts\":[],\"pending_credential_cleanups\":[]}";
        let remote = Documents::from([(super::super::NAMES[2].into(), remote_bytes.into())]);
        for local_bytes in ["null", "[]", "\"text\"", "1", "true"] {
            let local = Documents::from([(super::super::NAMES[2].into(), local_bytes.into())]);
            let pulled = pull(&local, &remote).unwrap();
            assert_eq!(pulled[super::super::NAMES[2]], remote_bytes);
        }
    }

    #[test]
    fn file_merge_settles_disjoint_route_additions() {
        let base_text = include_str!("../../config.example.yaml");
        let base: Value = serde_yaml::from_str(base_text).unwrap();
        let add_route = |name: &str, id: &str| {
            let mut document = base.clone();
            let mut route = document["model_list"][0].clone();
            route["model_name"] = json!(name);
            route["litellm_params"]["model"] = json!(format!("openai/{name}"));
            route["model_info"]["id"] = json!(id);
            document["model_list"].as_array_mut().unwrap().push(route);
            document["litellm_settings"]["public_model_groups"]
                .as_array_mut()
                .unwrap()
                .push(json!(name));
            serde_yaml::to_string(&document).unwrap()
        };
        let base = Documents::from([(super::super::NAMES[0].into(), base_text.to_owned())]);
        let local = Documents::from([(
            super::super::NAMES[0].into(),
            add_route("added-here", "aaaa0001"),
        )]);
        let remote = Documents::from([(
            super::super::NAMES[0].into(),
            add_route("added-there", "bbbb0002"),
        )]);
        let merged = merge(&base, &local, &remote).unwrap();
        let document: Value = serde_yaml::from_str(&merged[super::super::NAMES[0]]).unwrap();
        let names: Vec<&str> = document["model_list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["model_name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["default-chat", "added-here", "added-there"]);
        assert_eq!(
            document["litellm_settings"]["public_model_groups"],
            json!(["default-chat", "added-here", "added-there"])
        );
    }
}
