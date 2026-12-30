use serde_json::Value;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, LazyLock, Mutex},
    thread,
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const COMMAND: &[&str] = &["debug", "models", "--bundled"];
const RELEASE_CATALOG_ROOT: &str = "https://raw.githubusercontent.com/openai/codex";
const RELEASE_CATALOG_PATH: &str = "codex-rs/models-manager/models.json";
const RELEASE_CATALOG_TIMEOUT: Duration = Duration::from_secs(3);
const RELEASE_CATALOG_FAILURE_TTL: Duration = Duration::from_secs(60);
const RELEASE_CATALOG_MAX_VERSIONS: usize = 8;
const INSTALLED_CATALOG_MAX_PATHS: usize = 8;
const FALLBACK_INSTRUCTIONS: &str = "You are Codex, a coding agent.";

struct ReleaseCatalogCache {
    models: Vec<(String, Vec<Value>)>,
    failed: Vec<(String, Instant)>,
}

static RELEASE_CATALOG_CACHE: LazyLock<Mutex<ReleaseCatalogCache>> = LazyLock::new(|| {
    Mutex::new(ReleaseCatalogCache {
        models: Vec::new(),
        failed: Vec::new(),
    })
});
type InstalledCatalogKey = (PathBuf, u128, u64);
type InstalledCatalogEntry = (InstalledCatalogKey, Arc<Vec<Value>>);

#[derive(Default)]
struct InstalledCatalogCache {
    models: Vec<InstalledCatalogEntry>,
    observations: Vec<(PathBuf, Arc<()>)>,
}

impl InstalledCatalogCache {
    fn len(&self) -> usize {
        self.models.len()
    }

    // Order attempts before reading metadata: a delayed read is not evidence of
    // a newer executable, and a real rollback may have an earlier mtime.
    fn observe(&mut self, binary: &Path) -> Arc<()> {
        let token = Arc::new(());
        self.observations.retain(|(path, _)| path != binary);
        if self.observations.len() == INSTALLED_CATALOG_MAX_PATHS {
            self.observations.remove(0);
        }
        self.observations
            .push((binary.to_path_buf(), Arc::clone(&token)));
        token
    }

    fn publish(
        &mut self,
        token: &Arc<()>,
        key: InstalledCatalogKey,
        models: &Arc<Vec<Value>>,
    ) -> Option<InstalledCatalogEntry> {
        if !self
            .observations
            .iter()
            .any(|(_, current)| Arc::ptr_eq(current, token))
        {
            return None;
        }
        // Only successful loads consume FIFO capacity. Hand the displaced
        // catalog back to the caller for destruction outside the mutex.
        let displaced = self
            .models
            .iter()
            .position(|(cached, _)| cached.0 == key.0)
            .or_else(|| (self.len() == INSTALLED_CATALOG_MAX_PATHS).then_some(0))
            .map(|index| self.models.remove(index));
        if let Some((displaced_key, _)) = &displaced
            && displaced_key.0 != key.0
        {
            self.observations
                .retain(|(path, _)| path != &displaced_key.0);
        }
        self.models.push((key, Arc::clone(models)));
        displaced
    }
}

static INSTALLED_CATALOG_CACHE: LazyLock<Mutex<InstalledCatalogCache>> =
    LazyLock::new(|| Mutex::new(InstalledCatalogCache::default()));

#[cfg(target_os = "macos")]
fn package_entrypoint(resources: &Path) -> PathBuf {
    let package = resources.join("codex-cli");
    let manifest = std::fs::read(package.join("codex-package.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let entry = manifest
        .as_ref()
        .and_then(|value| value["entrypoint"].as_str())
        .filter(|entry| !entry.trim().is_empty())
        .filter(|entry| {
            !Path::new(entry).is_absolute()
                && !Path::new(entry)
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
        })
        .unwrap_or("bin/codex");
    package.join(entry)
}

pub(crate) fn candidates() -> Vec<PathBuf> {
    let mut result = Vec::new();
    if let Some(value) = std::env::var_os("YOUNG_ROUTER_CODEX_EXECUTABLE") {
        result.push(PathBuf::from(value));
    }
    #[cfg(target_os = "macos")]
    for root in [
        PathBuf::from("/Applications"),
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("Applications"),
    ] {
        for app in ["ChatGPT.app", "Codex.app"] {
            let resources = root.join(app).join("Contents/Resources");
            result.push(resources.join("codex"));
            result.push(package_entrypoint(&resources));
        }
    }
    for binary in ["codex", "codex-cli"] {
        if let Some(path) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(binary))
            .find(|path| path.is_file())
        {
            result.push(path);
        }
    }
    #[cfg(target_os = "windows")]
    for variable in [
        "LOCALAPPDATA",
        "APPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        if let Some(root) = std::env::var_os(variable).map(PathBuf::from) {
            for relative in [
                Path::new("Programs/ChatGPT/resources/codex.exe"),
                Path::new("ChatGPT/resources/codex.exe"),
                Path::new("OpenAI/Codex/codex.exe"),
                Path::new("Codex/codex.exe"),
            ] {
                result.push(root.join(relative));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    result.retain(|path| path.is_file() && seen.insert(path.clone()));
    result
}

fn parse_catalog(bytes: &[u8]) -> Option<Vec<Value>> {
    let payload: Value = serde_json::from_slice(bytes).ok()?;
    let models = payload["models"].as_array()?;
    Some(
        models
            .iter()
            .filter(|row| row["slug"].as_str().is_some_and(|s| !s.trim().is_empty()))
            .cloned()
            .collect(),
    )
}

fn run_catalog_with(binary: &Path, timeout: Duration, max_bytes: usize) -> Option<Vec<Value>> {
    let mut child = Command::new(binary)
        .args(COMMAND)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take((max_bytes + 1) as u64).read_to_end(&mut bytes);
        let _ = tx.send((result, bytes));
    });
    let deadline = Instant::now() + timeout;
    let mut captured = None;
    loop {
        if captured.is_none() {
            match rx.try_recv() {
                Ok((Ok(count), bytes)) => {
                    if count > max_bytes {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = reader.join();
                        return None;
                    }
                    captured = Some(bytes);
                }
                Ok((Err(_), _)) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return None,
            }
        }
        match child.try_wait().ok()? {
            Some(status) => {
                if captured.is_none() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(remaining) {
                        Ok((Ok(count), bytes)) if count <= max_bytes => captured = Some(bytes),
                        _ => return None,
                    }
                }
                let _ = reader.join();
                if !status.success() {
                    return None;
                }
                return captured.and_then(|bytes| parse_catalog(&bytes));
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => {}
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn run_catalog(binary: &Path) -> Option<Vec<Value>> {
    run_catalog_with(binary, TIMEOUT, MAX_BYTES)
}

fn installed_cache_key(binary: &Path) -> Option<InstalledCatalogKey> {
    let metadata = std::fs::metadata(binary).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((binary.to_path_buf(), modified, metadata.len()))
}

fn cached_installed_with(
    cache: &Mutex<InstalledCatalogCache>,
    binaries: impl IntoIterator<Item = PathBuf>,
    mut cache_key: impl FnMut(&Path) -> Option<InstalledCatalogKey>,
    mut load: impl FnMut(&Path) -> Option<Vec<Value>>,
) -> Vec<Value> {
    for binary in binaries {
        let observation = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observe(&binary);
        let Some(key) = cache_key(&binary) else {
            continue;
        };
        let cached = {
            let cache = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache
                .models
                .iter()
                .find(|(cached_key, _)| cached_key == &key)
                .map(|(_, models)| Arc::clone(models))
        };
        if let Some(models) = cached {
            return models.as_ref().clone();
        }
        if let Some(models) = load(&binary)
            && !models.is_empty()
        {
            let cached = Arc::new(models.clone());
            let displaced = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .publish(&observation, key, &cached);
            drop(displaced);
            return models;
        }
    }
    Vec::new()
}

pub fn cached() -> Vec<Value> {
    cached_installed_with(
        &INSTALLED_CATALOG_CACHE,
        candidates(),
        installed_cache_key,
        run_catalog,
    )
}

pub(crate) fn catalog_carries_native_profile(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    payload["models"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|model| {
            model["model_messages"]["instructions_template"]
                .as_str()
                .map(str::trim)
                .is_some_and(|template| !template.is_empty() && template != FALLBACK_INSTRUCTIONS)
        })
}

fn release_version_valid(version: &str) -> bool {
    let mut parts = version.splitn(2, '-');
    let stable = parts.next().unwrap_or_default();
    let pieces: Vec<_> = stable.split('.').collect();
    if pieces.len() != 3
        || pieces
            .iter()
            .any(|piece| piece.is_empty() || !piece.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    match parts.next() {
        None => true,
        Some(prerelease) => {
            !prerelease.is_empty()
                && prerelease
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.')
        }
    }
}

fn release_candidates(version: &str) -> Vec<String> {
    let base = version.split_once('-').map_or(version, |(base, _)| base);
    let stable = base.split('.').take(3).collect::<Vec<_>>().join(".");
    let mut candidates = Vec::new();
    for candidate in [version, base, &format!("{stable}-alpha.5"), &stable] {
        if !candidate.is_empty() && !candidates.iter().any(|value| value == candidate) {
            candidates.push(candidate.to_owned());
        }
    }
    candidates
}

fn release_catalog_url(version: &str) -> String {
    let root = std::env::var("YOUNG_ROUTER_CODEX_RELEASE_CATALOG_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| RELEASE_CATALOG_ROOT.to_owned());
    format!(
        "{}/rust-v{version}/{RELEASE_CATALOG_PATH}",
        root.trim_end_matches('/')
    )
}

enum ReleaseFetchError {
    TooLarge,
    Unavailable,
}

fn fetch_release_payload(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Vec<u8>, ReleaseFetchError> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
        .header(
            reqwest::header::USER_AGENT,
            crate::gateway::browser_user_agent(),
        )
        .send()
        .map_err(|_| ReleaseFetchError::Unavailable)?;
    if !response.status().is_success() {
        return Err(ReleaseFetchError::Unavailable);
    }
    let mut payload = Vec::new();
    response
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut payload)
        .map_err(|_| ReleaseFetchError::Unavailable)?;
    if payload.len() > MAX_BYTES {
        return Err(ReleaseFetchError::TooLarge);
    }
    Ok(payload)
}

fn fetch_release_payload_for_version(version: &str) -> Result<Vec<u8>, ()> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(RELEASE_CATALOG_TIMEOUT)
        .timeout(RELEASE_CATALOG_TIMEOUT)
        .build()
        .map_err(|_| ())?;
    for candidate in release_candidates(version) {
        match fetch_release_payload(&client, &release_catalog_url(&candidate)) {
            Ok(payload) => return Ok(payload),
            Err(ReleaseFetchError::TooLarge) => return Err(()),
            Err(ReleaseFetchError::Unavailable) => {}
        }
    }
    Err(())
}

fn parse_release_catalog(bytes: &[u8]) -> Result<Vec<Value>, ()> {
    let payload: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    Ok(payload["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| {
            row["slug"]
                .as_str()
                .is_some_and(|slug| !slug.trim().is_empty())
        })
        .cloned()
        .collect())
}

fn load_release_catalog_blocking(client_version: &str) -> Vec<Value> {
    let version = client_version.trim();
    if !release_version_valid(version) {
        return Vec::new();
    }
    let mut cache = RELEASE_CATALOG_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, models)) = cache.models.iter().find(|(key, _)| key == version) {
        return models.clone();
    }
    let now = Instant::now();
    cache.failed.retain(|(_, until)| *until > now);
    if cache.failed.iter().any(|(key, _)| key == version) {
        return Vec::new();
    }
    let Ok(payload) = fetch_release_payload_for_version(version) else {
        cache.failed.retain(|(key, _)| key != version);
        cache
            .failed
            .push((version.to_owned(), now + RELEASE_CATALOG_FAILURE_TTL));
        while cache.failed.len() > RELEASE_CATALOG_MAX_VERSIONS {
            cache.failed.remove(0);
        }
        return Vec::new();
    };
    let models = match parse_release_catalog(&payload) {
        Ok(models) => models,
        Err(()) => {
            cache.failed.retain(|(key, _)| key != version);
            cache
                .failed
                .push((version.to_owned(), now + RELEASE_CATALOG_FAILURE_TTL));
            while cache.failed.len() > RELEASE_CATALOG_MAX_VERSIONS {
                cache.failed.remove(0);
            }
            return Vec::new();
        }
    };
    cache.failed.retain(|(key, _)| key != version);
    if models.is_empty() {
        return Vec::new();
    }
    cache.models.retain(|(key, _)| key != version);
    cache.models.push((version.to_owned(), models.clone()));
    while cache.models.len() > RELEASE_CATALOG_MAX_VERSIONS {
        cache.models.remove(0);
    }
    models
}

/// Read the official Codex release catalog named by a remote client.
///
/// The request may arrive on an asynchronous gateway worker. `reqwest`'s
/// blocking client owns a runtime, so the bounded fetch runs on its own thread.
pub(crate) fn load_release_catalog(client_version: &str) -> Vec<Value> {
    let version = client_version.to_owned();
    thread::spawn(move || load_release_catalog_blocking(&version))
        .join()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(unix)]
    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    #[cfg(unix)]
    fn executable(script: &str) -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!(
            "codex-fixture-{}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, path)
    }

    fn installed_models(slug: &str) -> Vec<Value> {
        vec![serde_json::json!({"slug": slug})]
    }

    #[test]
    fn cached_installed_keeps_only_the_current_generation_per_path() {
        let cache = Mutex::new(Default::default());
        let binary = PathBuf::from("fixture-codex");
        for generation in 0..64_u128 {
            let modified = generation / 2;
            let len = 100 + (generation % 2) as u64;
            let expected = installed_models(&format!("generation-{generation}"));
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary.clone()],
                    |path| Some((path.to_path_buf(), modified, len)),
                    |_| {
                        assert!(
                            cache.try_lock().is_ok(),
                            "loading must not hold the cache lock"
                        );
                        Some(expected.clone())
                    },
                ),
                expected
            );
            assert_eq!(cache.lock().unwrap().len(), 1);
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary.clone()],
                    |path| Some((path.to_path_buf(), modified, len)),
                    |_| panic!("the current generation should be cached"),
                ),
                expected
            );
        }
    }

    #[test]
    fn cached_installed_bounds_paths_and_preserves_recent_cache_hits() {
        let cache = Mutex::new(Default::default());
        let total = INSTALLED_CATALOG_MAX_PATHS * 3;
        for index in 0..total {
            let binary = PathBuf::from(format!("fixture-codex-{index}"));
            let expected = installed_models(&format!("model-{index}"));
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary],
                    |path| Some((path.to_path_buf(), 1, 100)),
                    |_| Some(expected.clone()),
                ),
                expected
            );
            assert!(cache.lock().unwrap().len() <= INSTALLED_CATALOG_MAX_PATHS);
        }
        assert_eq!(cache.lock().unwrap().len(), INSTALLED_CATALOG_MAX_PATHS);
        for index in total - INSTALLED_CATALOG_MAX_PATHS..total {
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [PathBuf::from(format!("fixture-codex-{index}"))],
                    |path| Some((path.to_path_buf(), 1, 100)),
                    |_| panic!("a recent executable path should still be cached"),
                ),
                installed_models(&format!("model-{index}"))
            );
        }
        let mut reloaded = false;
        assert_eq!(
            cached_installed_with(
                &cache,
                [PathBuf::from("fixture-codex-0")],
                |path| Some((path.to_path_buf(), 1, 100)),
                |_| {
                    reloaded = true;
                    Some(installed_models("reloaded"))
                },
            ),
            installed_models("reloaded")
        );
        assert!(reloaded);
        assert_eq!(cache.lock().unwrap().len(), INSTALLED_CATALOG_MAX_PATHS);
    }

    #[test]
    fn cached_installed_hits_return_independent_model_rows() {
        let cache = Mutex::new(Default::default());
        let binary = PathBuf::from("fixture-codex");
        let mut models = cached_installed_with(
            &cache,
            [binary.clone()],
            |path| Some((path.to_path_buf(), 1, 100)),
            |_| Some(installed_models("original")),
        );
        models[0]["slug"] = serde_json::json!("changed");
        assert_eq!(
            cached_installed_with(
                &cache,
                [binary],
                |path| Some((path.to_path_buf(), 1, 100)),
                |_| panic!("a cache hit must not reload the executable"),
            ),
            installed_models("original")
        );
    }

    #[test]
    fn cached_installed_failed_and_empty_loads_retry_and_fall_through() {
        let cache = Mutex::new(Default::default());
        let binaries = ["missing", "failed", "empty", "fallback"].map(PathBuf::from);
        let mut loaded = Vec::new();
        for _ in 0..2 {
            assert_eq!(
                cached_installed_with(
                    &cache,
                    binaries.clone(),
                    |path| {
                        assert!(
                            cache.try_lock().is_ok(),
                            "metadata must be read outside the lock"
                        );
                        (path != Path::new("missing")).then(|| (path.to_path_buf(), 1, 100))
                    },
                    |path| {
                        assert!(
                            cache.try_lock().is_ok(),
                            "failed loads must also run outside the lock"
                        );
                        loaded.push(path.to_path_buf());
                        match path.to_str().unwrap() {
                            "failed" => None,
                            "empty" => Some(Vec::new()),
                            "fallback" => Some(installed_models("fallback")),
                            _ => panic!("a missing executable must not be loaded"),
                        }
                    },
                ),
                installed_models("fallback")
            );
        }
        assert_eq!(
            loaded,
            ["failed", "empty", "fallback", "failed", "empty"].map(PathBuf::from)
        );
        for binary in ["failed", "empty"].map(PathBuf::from) {
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary.clone()],
                    |path| Some((path.to_path_buf(), 1, 100)),
                    |_| Some(installed_models("recovered")),
                ),
                installed_models("recovered")
            );
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary],
                    |path| Some((path.to_path_buf(), 1, 100)),
                    |_| panic!("a recovered load should be cached"),
                ),
                installed_models("recovered")
            );
        }
        assert!(
            cached_installed_with(
                &cache,
                Vec::new(),
                |_| panic!("there are no candidates"),
                |_| panic!("there is nothing to load"),
            )
            .is_empty()
        );
    }

    fn assert_unsuccessful_candidates_preserve_cached_fallback(unsuccessful: Option<Vec<Value>>) {
        let cache = Mutex::new(Default::default());
        let fallback = PathBuf::from("fallback-codex");
        let binaries: Vec<_> = (0..INSTALLED_CATALOG_MAX_PATHS)
            .map(|index| PathBuf::from(format!("unsuccessful-codex-{index}")))
            .chain([fallback.clone()])
            .collect();
        let mut fallback_loads = 0;
        let mut unsuccessful_loads = 0;
        for traversal in 0..2 {
            let models = cached_installed_with(
                &cache,
                binaries.clone(),
                |path| Some((path.to_path_buf(), 1, 100)),
                |path| {
                    assert!(
                        cache.try_lock().is_ok(),
                        "loading must stay outside the lock"
                    );
                    if path == fallback {
                        fallback_loads += 1;
                        // The second traversal must hit the cache even if reloading
                        // this otherwise good fallback would transiently fail.
                        (traversal == 0).then(|| installed_models("fallback"))
                    } else {
                        unsuccessful_loads += 1;
                        unsuccessful.clone()
                    }
                },
            );
            assert_eq!(
                fallback_loads, 1,
                "unsuccessful candidates must not force a fallback reload"
            );
            assert_eq!(models, installed_models("fallback"));
        }
        assert_eq!(unsuccessful_loads, INSTALLED_CATALOG_MAX_PATHS * 2);
        assert_eq!(cache.lock().unwrap().len(), 1);
    }

    #[test]
    fn cached_installed_failed_candidates_do_not_evict_a_successful_fallback() {
        assert_unsuccessful_candidates_preserve_cached_fallback(None);
    }

    #[test]
    fn cached_installed_empty_candidates_do_not_evict_a_successful_fallback() {
        assert_unsuccessful_candidates_preserve_cached_fallback(Some(Vec::new()));
    }

    #[test]
    fn cached_installed_stale_metadata_observation_cannot_replace_a_newer_generation() {
        // A newer observation may represent a rollback to an older mtime.
        for (stale_modified, current_modified) in [(1, 2), (2, 1)] {
            let cache = Mutex::new(Default::default());
            let binary = PathBuf::from("fixture-codex");
            thread::scope(|scope| {
                let cache = &cache;
                let binary = &binary;
                let (observed_tx, observed_rx) = std::sync::mpsc::channel();
                let (resume_tx, resume_rx) = std::sync::mpsc::channel();
                let stale = scope.spawn(move || {
                    cached_installed_with(
                        cache,
                        [binary.clone()],
                        |path| {
                            assert!(
                                cache.try_lock().is_ok(),
                                "metadata must be read outside the lock"
                            );
                            let key = (path.to_path_buf(), stale_modified, 100);
                            observed_tx.send(()).unwrap();
                            // Pause after observing metadata, before the lookup
                            // or reservation can take the cache mutex.
                            resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                            Some(key)
                        },
                        |_| {
                            assert!(cache.try_lock().is_ok());
                            Some(installed_models("stale"))
                        },
                    )
                });
                observed_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                assert_eq!(
                    cached_installed_with(
                        cache,
                        [binary.clone()],
                        |path| Some((path.to_path_buf(), current_modified, 100)),
                        |_| Some(installed_models("current")),
                    ),
                    installed_models("current")
                );
                resume_tx.send(()).unwrap();
                assert_eq!(stale.join().unwrap(), installed_models("stale"));
            });
            let mut reloaded = false;
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary],
                    |path| Some((path.to_path_buf(), current_modified, 100)),
                    |_| {
                        reloaded = true;
                        Some(installed_models("current"))
                    },
                ),
                installed_models("current")
            );
            assert!(
                !reloaded,
                "stale metadata must not remove the newer catalog"
            );
            assert_eq!(cache.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn cached_installed_stale_completion_cannot_restore_an_older_generation() {
        for newer in [None, Some(installed_models("current"))] {
            let cache = Mutex::new(Default::default());
            let binary = PathBuf::from("fixture-codex");
            thread::scope(|scope| {
                let cache = &cache;
                let binary = &binary;
                let (started_tx, started_rx) = std::sync::mpsc::channel();
                let (resume_tx, resume_rx) = std::sync::mpsc::channel();
                let stale = scope.spawn(move || {
                    cached_installed_with(
                        cache,
                        [binary.clone()],
                        |path| Some((path.to_path_buf(), 1, 100)),
                        |_| {
                            started_tx.send(()).unwrap();
                            resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                            Some(installed_models("stale"))
                        },
                    )
                });
                started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                assert_eq!(
                    cached_installed_with(
                        cache,
                        [binary.clone()],
                        |path| Some((path.to_path_buf(), 2, 100)),
                        |_| newer.clone(),
                    ),
                    newer.clone().unwrap_or_default()
                );
                resume_tx.send(()).unwrap();
                assert_eq!(stale.join().unwrap(), installed_models("stale"));
            });
            let mut reloaded = false;
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary],
                    |path| Some((path.to_path_buf(), 2, 100)),
                    |_| {
                        reloaded = true;
                        Some(installed_models("current"))
                    },
                ),
                installed_models("current")
            );
            assert_eq!(reloaded, newer.is_none());
            assert_eq!(cache.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn cached_installed_stale_completion_cannot_resurrect_evicted_paths() {
        for reinsert in [false, true] {
            let cache = Mutex::new(Default::default());
            let binary = PathBuf::from("fixture-codex");
            thread::scope(|scope| {
                let cache = &cache;
                let binary = &binary;
                let (started_tx, started_rx) = std::sync::mpsc::channel();
                let (resume_tx, resume_rx) = std::sync::mpsc::channel();
                let stale = scope.spawn(move || {
                    cached_installed_with(
                        cache,
                        [binary.clone()],
                        |path| Some((path.to_path_buf(), 1, 100)),
                        |_| {
                            started_tx.send(()).unwrap();
                            resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                            Some(installed_models("stale"))
                        },
                    )
                });
                started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                for index in 0..INSTALLED_CATALOG_MAX_PATHS {
                    cached_installed_with(
                        cache,
                        [PathBuf::from(format!("other-codex-{index}"))],
                        |path| Some((path.to_path_buf(), 1, 100)),
                        |_| Some(installed_models("other")),
                    );
                }
                if reinsert {
                    assert_eq!(
                        cached_installed_with(
                            cache,
                            [binary.clone()],
                            |path| Some((path.to_path_buf(), 1, 100)),
                            |_| Some(installed_models("current")),
                        ),
                        installed_models("current")
                    );
                }
                resume_tx.send(()).unwrap();
                assert_eq!(stale.join().unwrap(), installed_models("stale"));
            });
            assert_eq!(cache.lock().unwrap().len(), INSTALLED_CATALOG_MAX_PATHS);
            let mut reloaded = false;
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [binary],
                    |path| Some((path.to_path_buf(), 1, 100)),
                    |_| {
                        reloaded = true;
                        Some(installed_models("current"))
                    },
                ),
                installed_models("current")
            );
            assert_eq!(reloaded, !reinsert);
            assert_eq!(cache.lock().unwrap().len(), INSTALLED_CATALOG_MAX_PATHS);
        }
    }

    #[test]
    fn cached_installed_stale_reload_cannot_resurrect_an_evicted_successful_path() {
        let cache = Mutex::new(Default::default());
        let binary = PathBuf::from("fixture-codex");
        cached_installed_with(
            &cache,
            [binary.clone()],
            |path| Some((path.to_path_buf(), 1, 100)),
            |_| Some(installed_models("original")),
        );
        for index in 1..INSTALLED_CATALOG_MAX_PATHS {
            cached_installed_with(
                &cache,
                [PathBuf::from(format!("other-codex-{index}"))],
                |path| Some((path.to_path_buf(), 1, 100)),
                |_| Some(installed_models("other")),
            );
        }
        thread::scope(|scope| {
            let cache = &cache;
            let binary = &binary;
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            let stale = scope.spawn(move || {
                cached_installed_with(
                    cache,
                    [binary.clone()],
                    |path| Some((path.to_path_buf(), 2, 100)),
                    |_| {
                        assert!(cache.try_lock().is_ok());
                        started_tx.send(()).unwrap();
                        resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                        Some(installed_models("stale"))
                    },
                )
            });
            started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            cached_installed_with(
                cache,
                [PathBuf::from(format!(
                    "other-codex-{INSTALLED_CATALOG_MAX_PATHS}"
                ))],
                |path| Some((path.to_path_buf(), 1, 100)),
                |_| Some(installed_models("other")),
            );
            resume_tx.send(()).unwrap();
            assert_eq!(stale.join().unwrap(), installed_models("stale"));
        });
        assert_eq!(cache.lock().unwrap().len(), INSTALLED_CATALOG_MAX_PATHS);
        for index in 1..=INSTALLED_CATALOG_MAX_PATHS {
            assert_eq!(
                cached_installed_with(
                    &cache,
                    [PathBuf::from(format!("other-codex-{index}"))],
                    |path| Some((path.to_path_buf(), 1, 100)),
                    |_| panic!("a stale reload must not evict a newer successful catalog"),
                ),
                installed_models("other")
            );
        }
        let mut reloaded = false;
        assert_eq!(
            cached_installed_with(
                &cache,
                [binary],
                |path| Some((path.to_path_buf(), 2, 100)),
                |_| {
                    reloaded = true;
                    Some(installed_models("current"))
                },
            ),
            installed_models("current")
        );
        assert!(
            reloaded,
            "the stale reload must not resurrect its evicted path"
        );
        assert_eq!(cache.lock().unwrap().len(), INSTALLED_CATALOG_MAX_PATHS);
    }

    #[test]
    fn parser_keeps_only_rows_with_a_nonempty_slug() {
        let rows = parse_catalog(
            br#"{"models":[{"slug":"alpha","field":1},{"slug":" "},{"name":"missing"}]}"#,
        )
        .unwrap();
        assert_eq!(rows, vec![serde_json::json!({"slug":"alpha","field":1})]);
        assert!(parse_catalog(br#"{"models":{}}"#).is_none());
        assert!(parse_catalog(b"not json").is_none());
    }

    #[test]
    fn release_versions_are_validated_and_expanded_like_original() {
        assert!(release_version_valid("0.177.4"));
        assert!(release_version_valid("0.178.0-alpha.5"));
        assert!(!release_version_valid(""));
        assert!(!release_version_valid("0.177"));
        assert!(!release_version_valid("0.177.4/../../other"));
        assert!(!release_version_valid("0.177.4-alpha_5"));
        assert_eq!(
            release_candidates("0.178.0-alpha.5"),
            vec!["0.178.0-alpha.5", "0.178.0"]
        );
        assert_eq!(
            release_candidates("0.177.4"),
            vec!["0.177.4", "0.177.4-alpha.5"]
        );
    }

    #[test]
    fn managed_catalog_native_profile_detection_uses_the_template_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model-catalog.json");
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "models": [{"slug": "fallback", "model_messages": {
                    "instructions_template": FALLBACK_INSTRUCTIONS
                }}]
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(!catalog_carries_native_profile(&path));
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "models": [{"slug": "native", "model_messages": {
                    "instructions_template": "Native client prompt"
                }}]
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(catalog_carries_native_profile(&path));
        fs::write(&path, b"not json").unwrap();
        assert!(!catalog_carries_native_profile(&path));
    }

    #[cfg(unix)]
    #[test]
    fn reads_bounded_native_catalog_from_an_executable() {
        let (_dir, binary) =
            executable(r#"printf '%s' '{"models":[{"slug":"native-model","priority":3}]}'"#);
        assert_eq!(
            run_catalog_with(&binary, Duration::from_secs(10), 256),
            Some(vec![
                serde_json::json!({"slug":"native-model","priority":3})
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_oversized_native_catalog_output() {
        let (_dir, binary) = executable("printf '1234567890123456'");
        assert!(run_catalog_with(&binary, Duration::from_secs(3), 8).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn kills_a_native_catalog_command_after_its_deadline() {
        let (_dir, binary) = executable("while :; do :; done");
        let started = Instant::now();
        assert!(run_catalog_with(&binary, Duration::from_millis(50), 256).is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
