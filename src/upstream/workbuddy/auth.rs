//! The legacy desktop file contains a protected session, not an API key.
use super::*;

pub(super) enum Source {
    Api(String),
    Mounted(PathBuf, String),
}
impl Source {
    pub fn load(stem: &str) -> Self {
        if crate::config::gateway_profile() {
            let path = std::env::var_os("WORKBUDDY_AUTH_FILE")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/data/workbuddy/auth/workbuddy-desktop.info"));
            return Self::Mounted(path, format!("{stem}_KEY"));
        }
        Self::Api(std::env::var(format!("{stem}_KEY")).unwrap_or_default())
    }
    pub async fn state(&self) -> Result<Option<String>, &'static str> {
        let key = match self {
            Self::Api(key) => key.trim().to_owned(),
            Self::Mounted(path, name) => {
                let bytes = tokio::fs::read(path).await.map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        "auth_file_missing"
                    } else {
                        "auth_file_unreadable"
                    }
                })?;
                let raw = std::str::from_utf8(&bytes).map_err(|_| "unsupported_auth_file")?;
                let mut selected = None;
                for line in raw
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with('#'))
                {
                    let (field, value) = line.split_once('=').ok_or("unsupported_auth_file")?;
                    if !matches!(
                        field.trim(),
                        "YOUNG_ROUTER_WORKBUDDY_KEY" | "YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY"
                    ) {
                        return Err("unsupported_auth_file");
                    }
                    if field.trim() == name {
                        selected = Some(value.trim().trim_matches(['"', '\'']).to_owned());
                    }
                }
                selected.unwrap_or_default()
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
}

pub(super) async fn open_app(provider: &str) -> Value {
    let name = if provider == GLOBAL {
        "WorkBuddy AI"
    } else {
        "WorkBuddy"
    };
    #[cfg(target_os = "macos")]
    let opened = !crate::config::gateway_profile()
        && tokio::process::Command::new("/usr/bin/open")
            .args(["-a", name])
            .output()
            .await
            .is_ok_and(|result| result.status.success());
    #[cfg(not(target_os = "macos"))]
    let opened = false;
    json!({"operation":"workbuddy_login","provider":provider,"display_name":display_name(provider),"app_name":name,"available":opened,"opened":opened,"detail":if opened{""}else{"app_unavailable"}})
}
