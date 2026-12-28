use crate::{
    activity::{Outcome, TaskId},
    core::Failure,
};
use std::{
    fs,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

const POLL: Duration = Duration::from_secs(1);
const RETRIES: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(2),
    Duration::from_secs(6),
    Duration::from_secs(15),
    Duration::from_secs(40),
];
const FALLBACK: Duration = Duration::from_secs(300);

#[derive(Clone, PartialEq, Eq)]
struct Signature(Option<(u128, u64)>);

#[derive(Clone, PartialEq, Eq)]
struct Signatures {
    config: Signature,
    disabled: Signature,
    runtime: Signature,
}

type Documents = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);

#[derive(Clone)]
struct Observation {
    signatures: Signatures,
    contents: Option<Documents>,
}

fn signature(path: &Path) -> std::io::Result<Signature> {
    match fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos());
            Ok(Signature(Some((modified, metadata.len()))))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Signature(None)),
        Err(error) => Err(error),
    }
}

fn signatures(config: &Path, runtime_settings: &Path) -> std::io::Result<Signatures> {
    Ok(Signatures {
        config: signature(config)?,
        disabled: signature(&config.with_extension("disabled-models.yaml"))?,
        runtime: signature(runtime_settings)?,
    })
}

fn documents(config: &Path, runtime_settings: &Path) -> std::io::Result<Documents> {
    let config_bytes = fs::read(config)?;
    let disabled = config.with_extension("disabled-models.yaml");
    let disabled_bytes = match fs::read(disabled) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let runtime_bytes = match fs::read(runtime_settings) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok((config_bytes, disabled_bytes, runtime_bytes))
}

fn observe(config: &Path, runtime_settings: &Path) -> Option<Observation> {
    let signatures = signatures(config, runtime_settings).ok()?;
    Some(Observation {
        signatures,
        contents: documents(config, runtime_settings).ok(),
    })
}

fn reload(app: &crate::App, previous: &Documents, current: &Documents) -> Result<bool, Failure> {
    let router_changed = previous.0 != current.0 || previous.1 != current.1;
    let settings_changed = previous.2 != current.2;
    if !router_changed && !settings_changed {
        return Ok(false);
    }
    let mut domains = Vec::new();
    if router_changed {
        domains.push("providers_models");
    }
    if settings_changed {
        domains.push("runtime");
    }
    let mut core = app
        .core
        .lock()
        .map_err(|_| ("persistence_error", "Unable to reload configuration"))?;
    let blocked = core.external_reload_blocked() || core.external_reload_blocked_for(&domains);
    if blocked {
        return Err((
            "unapplied_changes",
            "Apply or discard configuration and settings drafts before reloading the service",
        ));
    }
    let changed = match core.refresh_external_disk_state_checked(app, Some(&domains)) {
        Ok(changed) => changed,
        Err(error) => return Err(error),
    };
    if changed {
        app.activity.publish(core.rev, "service");
    }
    Ok(changed)
}

/// Refresh the file-delivered Codex catalog when its config points at our
/// managed file. URL delivery follows the live endpoint and is left alone.
pub(crate) fn refresh_static_codex_catalog(app: &crate::App) -> Result<bool, Failure> {
    let mut core = app
        .core
        .lock()
        .map_err(|_| ("persistence_error", "Unable to refresh Codex model catalog"))?;
    let changed = core.refresh_codex_managed_catalog(app)?;
    if changed {
        core.rev = core.rev.saturating_add(1);
        app.activity.publish(core.rev, "codex.model_catalog");
    }
    Ok(changed)
}

/// Keep an enabled Antigravity native bridge aligned with the live route
/// catalog after configuration edits. Its file is delivered to the client by
/// the bridge, so refreshing it does not need to restart the service.
fn refresh_native_antigravity_catalog(app: &crate::App) -> Result<bool, Failure> {
    let data = app.home.join(".gemini/antigravity");
    if !data.join("native_catalog.on").is_file() {
        return Ok(false);
    }
    let config = app.current();
    let listing = config.antigravity_native();
    if !listing["list"].is_array() {
        return Ok(false);
    }
    let base = app
        .proxy_endpoint
        .lock()
        .map_err(|_| ("persistence_error", "Unable to read the local API endpoint"))?
        .clone();
    crate::antigravity_runtime::refresh_endpoint(&app.home, &base).map_err(|_| {
        (
            "persistence_error",
            "Unable to refresh Antigravity endpoint",
        )
    })?;
    let key = config.key.clone();
    let rows = crate::antigravity_bridge::project(&listing, &base, &key);
    let path = crate::antigravity_bridge::data_path(&app.home);
    let before = fs::read(&path).ok();
    crate::antigravity_bridge::write(&path, &rows)
        .map_err(|_| ("persistence_error", "Unable to refresh Antigravity models"))?;
    let changed = fs::read(&path).ok() != before;
    if changed {
        let mut core = app
            .core
            .lock()
            .map_err(|_| ("persistence_error", "Unable to refresh Antigravity models"))?;
        core.reset_disk_domains(app, &["antigravity", "clients"]);
    }
    Ok(changed)
}

fn refresh_claude_picker(app: &crate::App) -> Result<bool, Failure> {
    let mut core = app
        .core
        .lock()
        .map_err(|_| ("persistence_error", "Unable to refresh Claude models"))?;
    if core.external_reload_blocked() {
        return Ok(false);
    }
    let changed = core.refresh_claude_model_picker(app)?;
    if changed {
        app.activity.publish(core.rev, "claude.model_list");
    }
    Ok(changed)
}

fn refresh_antigravity_default(app: &crate::App) -> Result<bool, Failure> {
    let mut core = app.core.lock().map_err(|_| {
        (
            "persistence_error",
            "Unable to refresh Antigravity's default model",
        )
    })?;
    let changed = core.refresh_antigravity_gateway_default(app)?;
    if changed {
        core.rev = core.rev.saturating_add(1);
        app.activity.publish(core.rev, "antigravity.default_model");
    }
    Ok(changed)
}

async fn refresh_operations(
    app: &crate::App,
    previous: &Documents,
    current: &Documents,
) -> (bool, Outcome, Vec<serde_json::Value>) {
    let mut succeeded = 0usize;
    let mut changed = false;
    let mut issues = Vec::new();
    match reload(app, previous, current) {
        Ok(operation_changed) => changed |= operation_changed,
        Err((code, message)) => issues.push(serde_json::json!({
            "phase": "adopt_external_routes",
            "code": code,
            "message": message,
        })),
    }
    record_model_context_refresh(
        &mut succeeded,
        &mut issues,
        crate::model_contexts::refresh_model_contexts_if_due(app.file.clone()).await,
    );
    record_refresh_result(
        &mut succeeded,
        &mut changed,
        &mut issues,
        "refresh_codex_model_catalog",
        refresh_static_codex_catalog(app),
    );
    record_refresh_result(
        &mut succeeded,
        &mut changed,
        &mut issues,
        "refresh_antigravity_model_list",
        refresh_native_antigravity_catalog(app),
    );
    record_refresh_result(
        &mut succeeded,
        &mut changed,
        &mut issues,
        "refresh_antigravity_model_list",
        refresh_antigravity_default(app),
    );
    record_refresh_result(
        &mut succeeded,
        &mut changed,
        &mut issues,
        "refresh_claude_model_list",
        refresh_claude_picker(app),
    );
    let outcome = if !issues.is_empty() {
        if succeeded > 0 {
            Outcome::Partial
        } else {
            Outcome::Failed
        }
    } else if succeeded > 0 {
        Outcome::Succeeded
    } else {
        Outcome::Skipped
    };
    (changed, outcome, issues)
}

fn record_refresh_result(
    succeeded: &mut usize,
    changed: &mut bool,
    issues: &mut Vec<serde_json::Value>,
    phase: &'static str,
    result: Result<bool, Failure>,
) {
    match result {
        Ok(operation_changed) => {
            *succeeded += 1;
            *changed |= operation_changed;
        }
        Err((code, message)) => issues.push(serde_json::json!({
            "phase": phase,
            "code": code,
            "message": message,
        })),
    }
}

fn record_model_context_refresh(
    succeeded: &mut usize,
    issues: &mut Vec<serde_json::Value>,
    result: Result<bool, String>,
) {
    match result {
        Ok(_) => *succeeded += 1,
        Err(message) => issues.push(serde_json::json!({
            "phase": "refresh_model_contexts",
            "code": "model_context_refresh_failed",
            "message": message,
        })),
    }
}

/// Adopt out-of-process router document edits without overwriting an open draft.
/// Failed or temporarily incomplete writes are retried on the original settle ladder.
pub(crate) fn scheduler(app: crate::Shared) -> impl Future<Output = ()> {
    // Take the baseline synchronously before publishing the service endpoint.
    let observed = observe(&app.file, app.settings.path());
    watch(app, observed)
}

async fn watch(app: crate::Shared, mut observed: Option<Observation>) {
    use tokio::time::{Instant, sleep};
    let (outcome, issues) = match documents(&app.file, app.settings.path()) {
        Ok(current) => {
            let (_, outcome, issues) = refresh_operations(&app, &current, &current).await;
            (outcome, issues)
        }
        Err(_) => (
            Outcome::Failed,
            vec![serde_json::json!({
                "phase": "refresh_client_models",
                "code": "persistence_error",
                "message": "Unable to read runtime configuration",
            })],
        ),
    };
    app.activity.scheduled.begin(TaskId::ClientModelSync);
    app.activity
        .scheduled
        .finish_with_issues(TaskId::ClientModelSync, outcome, issues);
    // The watched-document snapshot the Core last adopted. Every refresh pass
    // compares against this rather than the previous observation, so a change
    // blocked by an open draft is still retried after another watched file
    // (for example the runtime settings discard) moves beneath it.
    let mut baseline: Option<Documents> = observed
        .as_ref()
        .and_then(|observation| observation.contents.clone());
    let mut pending = Vec::<Instant>::new();
    let mut next_fallback = Instant::now() + FALLBACK;
    loop {
        let now = Instant::now();
        match signatures(&app.file, app.settings.path()) {
            Ok(current_signatures)
                if observed.as_ref().map(|value| &value.signatures)
                    != Some(&current_signatures) =>
            {
                let previous = observed.take().and_then(|observation| observation.contents);
                let current = documents(&app.file, app.settings.path()).ok();
                let content_changed = previous != current;
                if content_changed {
                    pending = RETRIES.iter().map(|delay| now + *delay).collect();
                }
                observed = Some(Observation {
                    signatures: current_signatures,
                    contents: current,
                });
            }
            Ok(_) => {}
            Err(_) => {}
        }
        let due = pending.iter().any(|at| *at <= now);
        let fallback = now >= next_fallback;
        if due || fallback {
            if due {
                pending.retain(|at| *at > now);
            } else {
                next_fallback = now + FALLBACK;
            }
            app.activity.scheduled.begin(TaskId::ClientModelSync);
            let (outcome, issues) = match documents(&app.file, app.settings.path()) {
                Ok(current) => {
                    let previous = baseline.as_ref().unwrap_or(&current);
                    // Client-generated catalogs are independent sidecars. An
                    // open editor draft blocks adopting an external router
                    // document, but must not block repairing those sidecars.
                    let (_, outcome, issues) = refresh_operations(&app, previous, &current).await;
                    let adopt_failed = issues.iter().any(|issue| {
                        issue.get("phase").and_then(|value| value.as_str())
                            == Some("adopt_external_routes")
                    });
                    if !adopt_failed {
                        baseline = Some(current);
                    }
                    (outcome, issues)
                }
                Err(_) => (
                    Outcome::Failed,
                    vec![serde_json::json!({
                        "phase": "refresh_client_models",
                        "code": "persistence_error",
                        "message": "Unable to read runtime configuration",
                    })],
                ),
            };
            app.activity
                .scheduled
                .finish_with_issues(TaskId::ClientModelSync, outcome, issues);
        }
        let next = pending.iter().copied().min().unwrap_or(next_fallback);
        app.activity
            .scheduled
            .plan(TaskId::ClientModelSync, Some(FALLBACK), Some(next));
        sleep(POLL.min(next.saturating_duration_since(Instant::now()))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_refresh_is_counted_separately_and_reports_its_own_failure() {
        let mut succeeded = 0;
        let mut issues = Vec::new();
        record_model_context_refresh(&mut succeeded, &mut issues, Ok(false));
        assert_eq!(succeeded, 1);
        assert!(issues.is_empty());

        record_model_context_refresh(
            &mut succeeded,
            &mut issues,
            Err("Model context refresh is unavailable".into()),
        );
        assert_eq!(succeeded, 1);
        assert_eq!(
            issues,
            vec![serde_json::json!({
                "phase": "refresh_model_contexts",
                "code": "model_context_refresh_failed",
                "message": "Model context refresh is unavailable",
            })]
        );
    }
}
