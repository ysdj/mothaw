//! The desktop app's sign-in, read the way the staged dsh-connect-workbuddy
//! library reads it: the live auth files in the app's own directories, their
//! encrypted fields opened with the key the installed app hands out, and the
//! freshest credential for this region selected per account.
//!
//! An explicit API key (env) still wins; the desktop scan is what serves a
//! machine where the user signed in through the WorkBuddy app and never
//! configured a key. `WORKBUDDY_AUTH_FILE` points the scan at one file, which
//! is how a gateway host without the app reads an exported sign-in.
use super::*;
use aes_gcm::{Aes256Gcm, KeyInit, aead::Aead};
use base64::Engine;
use sha2::{Digest, Sha256};

const LIVE_FILENAMES: [&str; 2] = ["workbuddy-desktop.info", "workbuddy-desktop-ai.info"];

pub(super) enum Source {
    Api(String),
    Desktop { global: bool },
}

/// One resolved desktop credential.
pub(super) struct DesktopCredential {
    pub access_token: String,
    pub nickname: Option<String>,
    pub domain: String,
    pub expires_at_ms: f64,
    pub uid: String,
    pub enterprise_id: String,
}

impl Source {
    pub fn load(stem: &str) -> Self {
        let key = std::env::var(format!("{stem}_KEY")).unwrap_or_default();
        if !key.trim().is_empty() {
            return Self::Api(key);
        }
        Self::Desktop {
            global: stem.contains("GLOBAL"),
        }
    }

    pub async fn state(&self) -> Result<Option<String>, &'static str> {
        let key = match self {
            Self::Api(key) => key.trim().to_owned(),
            Self::Desktop { global } => {
                return Ok(desktop_credential(*global)
                    .await
                    .map(|credential| credential.access_token));
            }
        };
        if key.is_empty() {
            return Ok(None);
        }
        if !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("invalid_api_key");
        }
        Ok(Some(key))
    }

    /// The account statement a desktop sign-in carries, for the status pane.
    pub async fn desktop(&self) -> Option<DesktopCredential> {
        match self {
            Self::Desktop { global } => desktop_credential(*global).await,
            _ => None,
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// The app's auth directories, in the library's probe order.
fn auth_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home_dir() {
        dirs.push(home.join(".workbuddy/auth"));
        dirs.push(home.join("Library/Application Support/CodeBuddyExtension/Data/Public/auth"));
    }
    dirs
}

/// The live auth files plus the timestamped backups beside them. The live
/// file always outranks a backup: the upstream revokes the backups' tokens
/// even while their stored expiry is still in the future.
fn candidate_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(explicit) = std::env::var_os("WORKBUDDY_AUTH_FILE").filter(|s| !s.is_empty()) {
        // An explicit path pins the directory: the backups beside it are still
        // scanned, as the library does.
        let path = PathBuf::from(explicit);
        files.push(path.clone());
        files.extend(backups_beside(&path));
        return files;
    }
    for dir in auth_dirs() {
        for name in LIVE_FILENAMES {
            files.push(dir.join(name));
        }
        for name in LIVE_FILENAMES {
            files.extend(backups_beside(&dir.join(name)));
        }
    }
    files
}

fn backups_beside(path: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(base)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| *name != base.to_string_lossy() && name.ends_with(".info"))
        .collect();
    names.sort();
    names.reverse();
    names.into_iter().map(|name| dir.join(name)).collect()
}

fn is_live_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| LIVE_FILENAMES.contains(&name))
}

/// The region a credential's login domain belongs to. The CN product is
/// single-homed, so an unrecognised spelling is CN, as the library does.
fn domain_is_global(domain: &str) -> bool {
    let lowered = domain.trim().to_ascii_lowercase();
    lowered == "workbuddy.ai"
        || lowered.ends_with(".workbuddy.ai")
        || lowered == "codebuddy.ai"
        || lowered.ends_with(".codebuddy.ai")
}

fn expiry_to_ms(value: f64) -> f64 {
    if value <= 0. {
        return 0.;
    }
    if value > 1_000_000_000_000. {
        value
    } else {
        value * 1000.
    }
}

// -- at-rest key ------------------------------------------------------------

/// The installed desktop app's binary, found through its bundle's own
/// Info.plist (the executable is named Electron, not after the product).
fn app_executable() -> Option<PathBuf> {
    if let Some(pinned) = std::env::var_os("WORKBUDDY_APP_EXECUTABLE").filter(|s| !s.is_empty()) {
        let path = PathBuf::from(pinned);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = home_dir() {
        roots.push(home.join("Applications"));
    }
    for root in roots {
        for bundle in ["WorkBuddy.app", "WorkBuddy AI.app"] {
            let bundle = root.join(bundle);
            let Ok(plist) = std::fs::read_to_string(bundle.join("Contents/Info.plist")) else {
                continue;
            };
            let Some(name) = plist
                .split("<key>CFBundleExecutable</key>")
                .nth(1)
                .and_then(|rest| rest.split("<string>").nth(1))
                .and_then(|rest| rest.split("</string>").next())
                .map(str::trim)
                .filter(|name| !name.is_empty() && !name.contains('/') && !name.contains('\\'))
            else {
                continue;
            };
            let executable = bundle.join("Contents/MacOS").join(name);
            if executable.is_file() {
                return Some(executable);
            }
        }
    }
    None
}

static AT_REST_KEY: tokio::sync::Mutex<Option<(Instant, Option<[u8; 32]>)>> =
    tokio::sync::Mutex::const_new(None);
const KEY_FAILURE_TTL: Duration = Duration::from_secs(60);

/// The 32-byte field key, derived from the payload the installed app hands
/// out through its own native binding. A success is cached for the process
/// lifetime; a failure for one minute so installing or launching the app
/// takes effect without a restart.
async fn at_rest_key() -> Option<[u8; 32]> {
    let mut cache = AT_REST_KEY.lock().await;
    if let Some((stamped, key)) = cache.as_ref() {
        if key.is_some() || stamped.elapsed() < KEY_FAILURE_TTL {
            return *key;
        }
    }
    let key = fetch_at_rest_key().await;
    *cache = Some((Instant::now(), key));
    key
}

/// Drop the cached key after an envelope key-id mismatch, so the next read
/// asks the app again.
async fn clear_at_rest_key() {
    *AT_REST_KEY.lock().await = None;
}

async fn fetch_at_rest_key() -> Option<[u8; 32]> {
    let executable = app_executable()?;
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(executable)
            .env("ELECTRON_RUN_AS_NODE", "1")
            .arg("-e")
            .arg(
                "try{process.stdout.write(process._linkedBinding('electron_browser_workbuddy_storage').loggerGet())}catch(e){process.exitCode=3;process.stderr.write(String(e&&e.message||e))}",
            )
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let payload: Value = serde_json::from_slice(&output.stdout).ok()?;
    let secret = payload.get("atRestSecretKey")?.as_str()?;
    if secret.is_empty() {
        return None;
    }
    // The app hashes the payload's base64 STRING, not its decoded bytes.
    Some(Sha256::digest(secret.as_bytes()).into())
}

fn key_id(key: &[u8; 32]) -> String {
    let digest: String = Sha256::digest(key)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    digest[..16].to_owned()
}

fn length_prefixed(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = (bytes.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
}

/// The authenticated additional data for one sym-v1 FIELD-framed envelope.
fn field_aad(envelope_key_id: &str, suite: u32) -> Vec<u8> {
    let mut aad = b"WB-AAD\0".to_vec();
    aad.push(1);
    aad.extend(length_prefixed("WBEV1"));
    aad.extend(length_prefixed("sym-v1"));
    aad.extend(suite.to_be_bytes());
    aad.extend(length_prefixed(envelope_key_id));
    aad.extend([2, 0, 0]);
    aad
}

fn is_encrypted_wrapper(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.len() == 2
        && object.get("$wbEncrypted") == Some(&json!(1))
        && object.get("envelope").is_some_and(Value::is_string)
}

/// Open one encrypted field. A key-id mismatch or a GCM tag failure is an
/// error, never a truncated token.
fn open_field(value: &Value, key: &[u8; 32]) -> Option<String> {
    let envelope = value.get("envelope")?.as_str()?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(envelope)
        .ok()?;
    let record: Value = serde_json::from_slice(&decoded).ok()?;
    let suite = record.get("suite")?.as_u64()? as u32;
    let envelope_key_id = record.get("keyId")?.as_str()?;
    if envelope_key_id != key_id(key) {
        return None;
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let nonce = b64.decode(record.get("nonce")?.as_str()?).ok()?;
    let tag = b64.decode(record.get("authTag")?.as_str()?).ok()?;
    let mut ciphertext = b64.decode(record.get("ciphertext")?.as_str()?).ok()?;
    ciphertext.extend_from_slice(&tag);
    let cipher = Aes256Gcm::new(key.into());
    let plain = cipher
        .decrypt(
            aes_gcm::Nonce::from_slice(&nonce),
            aes_gcm::aead::Payload {
                msg: &ciphertext,
                aad: &field_aad(envelope_key_id, suite),
            },
        )
        .ok()?;
    String::from_utf8(plain).ok()
}

/// A credential field: a plain string passes through; an encrypted wrapper
/// needs the key. None means the field could not be read.
fn credential_field(value: Option<&Value>, key: Option<&[u8; 32]>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        wrapper if is_encrypted_wrapper(wrapper) => open_field(wrapper, key?),
        _ => None,
    }
}

fn optional_field(value: Option<&Value>, key: Option<&[u8; 32]>) -> Option<String> {
    credential_field(value, key).filter(|text| !text.is_empty())
}

fn has_encrypted_fields(document: &Value) -> bool {
    let auth = document
        .get("auth")
        .filter(|v| v.is_object())
        .unwrap_or(document);
    let account = document
        .get("account")
        .filter(|v| v.is_object())
        .unwrap_or(document);
    [
        auth.get("accessToken"),
        auth.get("refreshToken"),
        auth.get("domain"),
        account.get("nickname"),
        account.get("uin"),
        account.get("uid"),
        account.get("enterpriseId"),
    ]
    .into_iter()
    .flatten()
    .any(is_encrypted_wrapper)
}

/// The key id the first encrypted token field was sealed with, when readable.
/// A mismatch with the cached key says the app rotated its key, not that the
/// file is corrupt.
fn encrypted_credential_key_id(document: &Value) -> Option<String> {
    let auth = document
        .get("auth")
        .filter(|value| value.is_object())
        .unwrap_or(document);
    ["accessToken", "refreshToken"]
        .into_iter()
        .find_map(|field| {
            let envelope = auth
                .get(field)
                .filter(|value| is_encrypted_wrapper(value))?
                .get("envelope")?
                .as_str()?;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(envelope)
                .ok()?;
            serde_json::from_slice::<Value>(&decoded).ok()?["keyId"]
                .as_str()
                .map(str::to_owned)
        })
}

struct ParsedAuth {
    credential: DesktopCredential,
    last_refresh_ms: Option<f64>,
    live: bool,
}

/// Parse one auth document in either on-disk shape (nested auth/account or
/// flat). None when it carries no readable access token.
fn parse_auth(text: &str, path: &Path, key: Option<&[u8; 32]>) -> Option<ParsedAuth> {
    let document: Value = serde_json::from_str(text).ok()?;
    if !document.is_object() {
        return None;
    }
    let auth = document
        .get("auth")
        .filter(|v| v.is_object())
        .unwrap_or(&document);
    let account = document
        .get("account")
        .filter(|v| v.is_object())
        .unwrap_or(&document);
    let access_token = credential_field(auth.get("accessToken"), key)?;
    if access_token.is_empty() {
        return None;
    }
    let expires_at_ms = auth
        .get("expiresAt")
        .and_then(Value::as_f64)
        .map(expiry_to_ms)
        .unwrap_or(0.);
    let last_refresh_ms = auth
        .get("lastRefreshTime")
        .and_then(Value::as_f64)
        .map(expiry_to_ms);
    let domain = optional_field(auth.get("domain"), key).unwrap_or_default();
    let nickname = optional_field(account.get("nickname"), key);
    let uid = optional_field(account.get("uid"), key).unwrap_or_default();
    let enterprise_id = optional_field(account.get("enterpriseId"), key).unwrap_or_default();
    Some(ParsedAuth {
        credential: DesktopCredential {
            access_token,
            nickname,
            domain,
            expires_at_ms,
            uid,
            enterprise_id,
        },
        last_refresh_ms,
        live: is_live_file(path),
    })
}

/// Whether one read outranks another for the same account: the live file
/// first, then the most recent refresh, then the expiry.
fn is_fresher(candidate: &ParsedAuth, incumbent: &ParsedAuth) -> bool {
    if candidate.live != incumbent.live {
        return candidate.live;
    }
    match (candidate.last_refresh_ms, incumbent.last_refresh_ms) {
        (Some(a), Some(b)) if a != b => return a > b,
        (Some(_), None) => return true,
        (None, Some(_)) => return false,
        _ => {}
    }
    candidate.credential.expires_at_ms > incumbent.credential.expires_at_ms
}

/// The freshest credential for one region, read from the desktop app's own
/// files. An expired token still answers (the upstream's 401 is the
/// informative result); a machine with no sign-in answers None.
async fn desktop_credential(global: bool) -> Option<DesktopCredential> {
    best_desktop_auth(global)
        .await
        .map(|(_, _, parsed)| parsed.credential)
}

/// The freshest credential for one region together with the file it came from
/// and that file's document.
async fn best_desktop_auth(global: bool) -> Option<(PathBuf, Value, ParsedAuth)> {
    let mut key = None;
    let mut best: Option<(PathBuf, Value, ParsedAuth)> = None;
    for path in candidate_files() {
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        // One unreadable candidate never hides the others: each file is
        // probed on its own, as the library does.
        let Ok(document) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let mut parsed = parse_auth(&text, &path, None);
        if parsed.is_none() && has_encrypted_fields(&document) {
            if key.is_none() {
                key = at_rest_key().await;
            }
            parsed = parse_auth(&text, &path, key.as_ref());
            if parsed.is_none()
                && let Some(cached) = key
                && let Some(envelope) = encrypted_credential_key_id(&document)
                && envelope != key_id(&cached)
            {
                // The app rotated its key since this process cached one.
                clear_at_rest_key().await;
                key = at_rest_key().await;
                if key != Some(cached) {
                    parsed = parse_auth(&text, &path, key.as_ref());
                }
            }
        }
        let Some(parsed) = parsed else {
            continue;
        };
        if domain_is_global(&parsed.credential.domain) != global {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, _, incumbent)| is_fresher(&parsed, incumbent))
        {
            best = Some((path, document, parsed));
        }
    }
    best
}

/// The desktop sign-in as a plain document for a gateway host: the winning
/// file with every sealed field opened and every other key preserved verbatim,
/// so a host without the app reads exactly the numbers this machine reads.
pub(super) async fn export_plain(global: bool) -> Result<(PathBuf, String, DesktopCredential)> {
    let (path, mut document, _) = best_desktop_auth(global)
        .await
        .context("no WorkBuddy desktop sign-in was found for this region")?;
    open_document(&mut document, at_rest_key().await.as_ref())?;
    let text = format!("{}\n", serde_json::to_string_pretty(&document)?);
    // Read the export back the way the host will: with no key at all.
    let plain = parse_auth(&text, &path, None)
        .context("the exported document carries no readable access token")?;
    anyhow::ensure!(
        !text.contains("$wbEncrypted"),
        "the exported document still carries sealed fields"
    );
    Ok((path, text, plain.credential))
}

/// Open every sealed field in a document, leaving every other value as it is.
fn open_document(value: &mut Value, key: Option<&[u8; 32]>) -> Result<()> {
    if is_encrypted_wrapper(value) {
        let key = key.context("the app did not hand out its at-rest key")?;
        let opened = open_field(value, key)
            .context("a sealed field could not be opened with the app's key")?;
        *value = Value::String(opened);
        return Ok(());
    }
    match value {
        Value::Object(fields) => {
            for field in fields.values_mut() {
                open_document(field, key)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                open_document(item, key)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) async fn open_app(provider: &str) -> Value {
    let name = if provider == GLOBAL {
        "WorkBuddy AI"
    } else {
        "WorkBuddy"
    };
    #[cfg(target_os = "macos")]
    let installed = !crate::config::gateway_profile() && app_executable().is_some();
    #[cfg(not(target_os = "macos"))]
    let installed = false;
    #[cfg(target_os = "macos")]
    let opened = installed
        && tokio::process::Command::new("/usr/bin/open")
            .args(["-a", name])
            .output()
            .await
            .is_ok_and(|result| result.status.success());
    #[cfg(not(target_os = "macos"))]
    let opened = false;
    json!({"operation":"workbuddy_login","provider":provider,"display_name":display_name(provider),"app_name":name,"installed":installed,"available":opened,"opened":opened,"detail":if opened{""}else if installed{"app_open_failed"}else{"app_unavailable"}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_follows_the_login_domain() {
        assert!(!domain_is_global("www.codebuddy.cn"));
        assert!(!domain_is_global("copilot.tencent.com"));
        assert!(!domain_is_global(""));
        assert!(domain_is_global("www.workbuddy.ai"));
        assert!(domain_is_global("sub.codebuddy.ai"));
        assert!(!domain_is_global("codebuddy.cn.evil.com"));
    }

    #[test]
    fn live_file_outranks_a_fresher_backup() {
        let parsed = |live: bool, refresh: f64, expiry: f64| ParsedAuth {
            credential: DesktopCredential {
                access_token: "t".into(),
                nickname: None,
                domain: String::new(),
                expires_at_ms: expiry,
                uid: String::new(),
                enterprise_id: String::new(),
            },
            last_refresh_ms: Some(refresh),
            live,
        };
        let live = parsed(true, 1., 100.);
        let backup = parsed(false, 2., 9999.);
        assert!(is_fresher(&live, &backup));
        assert!(!is_fresher(&backup, &live));
        assert!(is_fresher(
            &parsed(false, 3., 1.),
            &parsed(false, 2., 9999.)
        ));
    }

    #[test]
    fn flat_plain_document_parses() {
        let text = json!({
            "accessToken": "token-1",
            "expiresAt": 1_800_922_419_726_u64,
            "domain": "www.codebuddy.cn",
            "nickname": "Example",
            "uin": "123"
        })
        .to_string();
        let parsed = parse_auth(&text, Path::new("/x/workbuddy-desktop.info"), None).unwrap();
        assert_eq!(parsed.credential.access_token, "token-1");
        assert_eq!(parsed.credential.nickname.as_deref(), Some("Example"));
        assert!(parsed.live);
        assert_eq!(parsed.credential.expires_at_ms, 1_800_922_419_726.);
        let seconds = json!({"accessToken":"t","expiresAt":1_800_922_419_u64}).to_string();
        let parsed = parse_auth(&seconds, Path::new("/x/backup.info"), None).unwrap();
        assert_eq!(parsed.credential.expires_at_ms, 1_800_922_419_000.);
        assert!(!parsed.live);
    }

    #[test]
    fn encrypted_wrapper_needs_the_key() {
        let wrapper = json!({"$wbEncrypted":1,"envelope":"e30="});
        assert!(is_encrypted_wrapper(&wrapper));
        assert!(!is_encrypted_wrapper(&json!({"$wbEncrypted":1})));
        assert!(credential_field(Some(&wrapper), None).is_none());
        let document = json!({"auth":{"accessToken":wrapper},"account":{"uid":"u"}});
        assert!(has_encrypted_fields(&document));
        assert!(
            parse_auth(
                &document.to_string(),
                Path::new("/x/workbuddy-desktop.info"),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn aad_matches_the_library_transcript() {
        // The transcript is length-prefixed and domain-separated; a wrong
        // byte fails the GCM tag, so pin its exact shape.
        let aad = field_aad("9127dea1b44020a7", 1);
        let mut expected = b"WB-AAD\0".to_vec();
        expected.push(1);
        expected.extend([0, 0, 0, 5]);
        expected.extend(b"WBEV1");
        expected.extend([0, 0, 0, 6]);
        expected.extend(b"sym-v1");
        expected.extend([0, 0, 0, 1]);
        expected.extend([0, 0, 0, 16]);
        expected.extend(b"9127dea1b44020a7");
        expected.extend([2, 0, 0]);
        assert_eq!(aad, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_rotated_key_is_read_again_and_the_export_opens_every_field() {
        use aes_gcm::aead::Payload;
        use std::os::unix::fs::PermissionsExt;

        fn seal(plain: &str, secret: &str) -> Value {
            let key: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
            let id = key_id(&key);
            let nonce = [7u8; 12];
            let sealed = Aes256Gcm::new((&key).into())
                .encrypt(
                    aes_gcm::Nonce::from_slice(&nonce),
                    Payload {
                        msg: plain.as_bytes(),
                        aad: &field_aad(&id, 1),
                    },
                )
                .unwrap();
            let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
            let b64 = base64::engine::general_purpose::STANDARD;
            json!({"$wbEncrypted": 1, "envelope": b64.encode(json!({
                "suite": 1, "keyId": id,
                "nonce": b64.encode(nonce), "authTag": b64.encode(tag), "ciphertext": b64.encode(ciphertext)
            }).to_string())})
        }

        let _guard = crate::workbuddy::AUTH_ENV
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        clear_at_rest_key().await;
        let directory = tempfile::tempdir().unwrap();
        // The fake app hands out the stale key once and the rotated one after.
        let app = directory.path().join("app");
        std::fs::write(
            &app,
            format!(
                "#!/bin/sh\n\
                 state=\"$YR_KEY_STATE/calls\"\n\
                 count=$(cat \"$state\" 2>/dev/null || echo 0)\n\
                 count=$((count + 1))\n\
                 echo \"$count\" > \"$state\"\n\
                 if [ \"$count\" -le 1 ]; then printf '%s' '{stale}'; else printf '%s' '{rotated}'; fi\n",
                stale = json!({"atRestSecretKey": "stale-key"}).to_string(),
                rotated = json!({"atRestSecretKey": "rotated-key"}).to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = directory.path().join("workbuddy-desktop.info");
        std::fs::write(
            &file,
            json!({
                "auth": {
                    "accessToken": seal("token-1", "rotated-key"),
                    "refreshToken": seal("refresh-1", "rotated-key"),
                    "domain": "www.codebuddy.cn",
                    "expiresAt": 1_800_000_000_000_u64,
                    "lastRefreshTime": 1_798_500_000_000_u64
                },
                "account": {"nickname": seal("Example", "rotated-key"), "uid": "u-1", "enterpriseId": "e-1"}
            })
            .to_string(),
        )
        .unwrap();
        unsafe {
            std::env::set_var("WORKBUDDY_AUTH_FILE", &file);
            std::env::set_var("WORKBUDDY_APP_EXECUTABLE", &app);
            std::env::set_var("YR_KEY_STATE", directory.path());
        }
        let credential = desktop_credential(false)
            .await
            .expect("the rotated key opens the credential");
        let (_, text, exported) = export_plain(false).await.unwrap();
        unsafe {
            std::env::remove_var("WORKBUDDY_AUTH_FILE");
            std::env::remove_var("WORKBUDDY_APP_EXECUTABLE");
            std::env::remove_var("YR_KEY_STATE");
        }
        clear_at_rest_key().await;
        assert_eq!(credential.access_token, "token-1");
        assert_eq!(credential.nickname.as_deref(), Some("Example"));
        assert_eq!(exported.access_token, "token-1");
        assert!(!text.contains("$wbEncrypted"));
        let reopened: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reopened["auth"]["refreshToken"], "refresh-1");
        assert_eq!(reopened["account"]["nickname"], "Example");
        assert_eq!(reopened["auth"]["expiresAt"], json!(1_800_000_000_000_u64));
        assert_eq!(
            reopened["auth"]["lastRefreshTime"],
            json!(1_798_500_000_000_u64)
        );
    }
}
