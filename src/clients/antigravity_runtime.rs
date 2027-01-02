//! Antigravity reads CLOUD_CODE_URL during environment resolution. The URL
//! identifies a local-only route on the existing gateway.
use anyhow::Result;
use std::{
    fs,
    path::{Path, PathBuf},
};
const ENV_START: &str = "# >>> young-router Antigravity native catalog >>>";
const ENV_END: &str = "# <<< young-router Antigravity native catalog <<<";
const ENV_SCRIPT: &str = r#"function _young_router_antigravity_url {
  local url
  [ -r "$HOME/.gemini/antigravity/native_catalog.on" ] || return 1
  url=$(command cat "$HOME/.gemini/antigravity/native_catalog.on") || return 1
  command curl -fs -m 1 --noproxy '*' -o /dev/null "$url/health" 2>/dev/null || return 1
  printf '%s\n' "$url"
}
if [ -n "${ANTIGRAVITY_RESOLVING_ENVIRONMENT:-}" ]; then
  if _yr_agy=$(_young_router_antigravity_url); then
    export CLOUD_CODE_URL="$_yr_agy"
  fi
  unset _yr_agy
else
  function agy {
    local url
    if url=$(_young_router_antigravity_url); then
      CLOUD_CODE_URL="$url" command agy "$@"
    else
      command agy "$@"
    fi
  }
fi"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub enabled: bool,
    pub service: String,
}

fn client_installed(home: &Path) -> bool {
    if let Some(path) = std::env::var_os("YOUNG_ROUTER_ANTIGRAVITY_APP") {
        return PathBuf::from(path).exists();
    }
    #[cfg(target_os = "macos")]
    {
        [
            PathBuf::from("/Applications/Antigravity.app"),
            home.join("Applications/Antigravity.app"),
            PathBuf::from("/Applications/Antigravity IDE.app"),
        ]
        .iter()
        .any(|path| path.join("Contents/Resources/app.asar").is_file())
    }
    #[cfg(target_os = "windows")]
    {
        let _ = home;
        false
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = home;
        false
    }
}

pub fn client_available(home: &Path) -> bool {
    client_installed(home)
}

fn profile_path(home: &Path) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("YOUNG_ROUTER_ANTIGRAVITY_PROFILE") {
        return Ok(PathBuf::from(path));
    }
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.ends_with("/bash") {
        for name in [".bash_profile", ".bash_login", ".profile"] {
            let path = home.join(name);
            if path.is_file() {
                return Ok(path);
            }
        }
        return Ok(home.join(".bash_profile"));
    }
    if shell.ends_with("/zsh") || shell.is_empty() {
        return Ok(home.join(".zshrc"));
    }
    anyhow::bail!("The Antigravity native catalog requires a bash or zsh login profile")
}

fn without_profile_block(raw: &str) -> String {
    let Some(start) = raw.find(ENV_START) else {
        return raw.to_owned();
    };
    let Some(relative_end) = raw[start..].find(ENV_END) else {
        return raw.to_owned();
    };
    let mut end = start + relative_end + ENV_END.len();
    while end < raw.len() && matches!(raw.as_bytes()[end], b'\r' | b'\n') {
        end += 1;
    }
    format!("{}{}", &raw[..start], &raw[end..])
}

fn update_profile(home: &Path, enable: bool) -> Result<()> {
    let path = profile_path(home)?;
    let before = fs::read_to_string(&path).or_else(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Ok(String::new())
        } else {
            Err(e)
        }
    })?;
    let cleaned = without_profile_block(&before);
    let after = if enable {
        format!(
            "{}\n\n{ENV_START}\n{ENV_SCRIPT}\n{ENV_END}\n",
            cleaned.trim_end()
        )
    } else {
        cleaned
    };
    if after != before {
        fs::write(path, after)?;
    }
    Ok(())
}

fn marker(home: &Path) -> PathBuf {
    home.join(".gemini/antigravity/native_catalog.on")
}

pub fn refresh_endpoint(home: &Path, base: &str) -> Result<()> {
    let path = marker(home);
    let url = reqwest::Url::parse(base)?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("Missing gateway port"))?;
    let host = if url.host_str().is_some_and(|s| s.starts_with('[')) {
        "[::1]"
    } else {
        "127.0.0.1"
    };
    let previous = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let token = previous
        .trim()
        .rsplit_once("/antigravity/")
        .and_then(|(_, s)| uuid::Uuid::parse_str(s).ok())
        .unwrap_or_else(uuid::Uuid::new_v4);
    let next = format!("http://{host}:{port}/antigravity/{token}\n");
    if previous != next {
        crate::config::save(&path, &next)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn retire_old_service(home: &Path) -> Result<()> {
    let port = home.join(".gemini/antigravity/native_catalog.port");
    if !port.is_file() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        const LABEL: &str = "com.youngrouter.antigravity.native-catalog";
        let path = home.join(format!("Library/LaunchAgents/{LABEL}.plist"));
        if path.is_file() {
            let content = fs::read_to_string(&path)?;
            anyhow::ensure!(
                content.contains(&format!("<key>Label</key><string>{LABEL}</string>"))
                    && content.contains("/antigravity-bridge/scripts/desktop-service.mjs</string>")
                    && content.contains(&format!(
                        "<string>{}/.gemini/antigravity</string>",
                        home.display()
                    )),
                "Unknown Antigravity service owner"
            );
            let domain = format!("gui/{}", unsafe { libc::getuid() });
            let result = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &domain])
                .arg(&path)
                .output()?;
            if !result.status.success() {
                let loaded = std::process::Command::new("/bin/launchctl")
                    .args(["print", &format!("{domain}/{LABEL}")])
                    .output()?;
                anyhow::ensure!(
                    !loaded.status.success(),
                    "Unable to unload the old catalog service"
                );
            }
            fs::remove_file(path)?;
        }
    }
    fs::remove_file(port)?;
    Ok(())
}

pub fn install_native(
    home: &Path,
    listing: &serde_json::Value,
    base_url: &str,
    api_key: &str,
) -> Result<Status> {
    anyhow::ensure!(client_installed(home), "Antigravity is not installed");
    let entries = crate::antigravity_bridge::project(listing, base_url, api_key);
    anyhow::ensure!(
        !entries.is_empty(),
        "Mothaw exposes no models for Antigravity"
    );
    let models = crate::antigravity_bridge::data_path(home);
    let files = [models.clone(), marker(home), profile_path(home)?];
    let previous = files
        .iter()
        .map(|path| match fs::read(path) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    crate::antigravity_bridge::write(&models, &entries).map_err(anyhow::Error::msg)?;
    if let Err(error) = refresh_endpoint(home, base_url)
        .and_then(|_| update_profile(home, true))
        .and_then(|_| retire_old_service(home))
    {
        for (path, saved) in files.iter().zip(previous) {
            match saved {
                Some(bytes) => fs::write(path, bytes)?,
                None if path.exists() => fs::remove_file(path)?,
                None => {}
            }
        }
        return Err(error);
    }
    Ok(Status {
        enabled: true,
        service: "running".into(),
    })
}

pub fn remove_native(home: &Path) -> Result<Status> {
    retire_old_service(home)?;
    update_profile(home, false)?;
    crate::antigravity_bridge::remove(&crate::antigravity_bridge::data_path(home))
        .map_err(anyhow::Error::msg)?;
    if marker(home).exists() {
        fs::remove_file(marker(home))?;
    }
    Ok(Status {
        enabled: false,
        service: "stopped".into(),
    })
}

pub fn reconcile(home: &Path) -> Status {
    if !marker(home).is_file() {
        return Status {
            enabled: false,
            service: "unknown".into(),
        };
    }
    let result = update_profile(home, true).and_then(|_| retire_old_service(home));
    Status {
        enabled: true,
        service: if result.is_ok() {
            "running"
        } else {
            "unavailable"
        }
        .into(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_catalog_migrates_and_follows_the_gateway_without_a_service() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let data = home.join(".gemini/antigravity");
        fs::create_dir_all(&data).unwrap();
        fs::write(marker(home), "1\n").unwrap();
        let old_port = data.join("native_catalog.port");
        fs::write(&old_port, "40100").unwrap();
        let models = crate::antigravity_bridge::data_path(home);
        fs::write(
            &models,
            r#"{"models":[{"name":"mine"},{"name":"managed","youngRouter":true}]}"#,
        )
        .unwrap();
        let profile = profile_path(home).unwrap();
        assert!(profile.starts_with(home));
        fs::write(&profile, "# keep\n").unwrap();
        assert_eq!(reconcile(home).service, "running");
        assert!(!old_port.exists());
        refresh_endpoint(home, "http://127.0.0.1:12390/v1").unwrap();
        let before = fs::read_to_string(marker(home)).unwrap();
        refresh_endpoint(home, "http://127.0.0.1:12391/v1").unwrap();
        assert_eq!(
            fs::read_to_string(marker(home)).unwrap(),
            before.replace(":12390/", ":12391/")
        );
        remove_native(home).unwrap();
        assert!(!marker(home).exists());
        assert_eq!(fs::read_to_string(profile).unwrap().trim(), "# keep");
        let (_, rows) =
            crate::antigravity_bridge::parse(&fs::read_to_string(models).unwrap()).unwrap();
        assert_eq!(rows, vec![serde_json::json!({"name":"mine"})]);
    }

    #[test]
    fn no_marker_leaves_native_service_disabled() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            reconcile(dir.path()),
            Status {
                enabled: false,
                service: "unknown".into()
            }
        );
    }

    #[test]
    fn enabled_bridge_restores_missing_profile_block_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::create_dir_all(marker(home).parent().unwrap()).unwrap();
        fs::write(marker(home), "http://127.0.0.1:12390/antigravity/test\n").unwrap();
        let profile = profile_path(home).unwrap();
        fs::write(&profile, "# user settings\n").unwrap();

        assert_eq!(reconcile(home).service, "running");
        let saved = fs::read_to_string(&profile).unwrap();
        assert!(saved.starts_with("# user settings\n"));
        assert!(saved.contains(ENV_START));
        assert!(saved.contains("function agy"));
        assert_eq!(reconcile(home).service, "running");
        assert_eq!(fs::read_to_string(profile).unwrap(), saved);
    }

    #[cfg(unix)]
    #[test]
    fn profile_routes_desktop_and_cli_without_exporting_the_url_to_the_shell() {
        use std::{os::unix::fs::PermissionsExt, process::Command};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let url = "http://127.0.0.1:12390/antigravity/test";
        fs::create_dir_all(marker(home).parent().unwrap()).unwrap();
        fs::write(marker(home), url).unwrap();
        assert_eq!(reconcile(home).service, "running");
        for (name, script) in [
            ("curl", "#!/bin/sh\n[ \"$GATEWAY_READY\" = 1 ]\n"),
            (
                "agy",
                "#!/bin/sh\nprintf '%s %s' \"$CLOUD_CODE_URL\" \"$1\"\n",
            ),
        ] {
            let bin = home.join(name);
            fs::write(&bin, script).unwrap();
            fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for (resolving, ready, expected) in [
            ("1", "1", format!("{url} {url} models")),
            ("", "1", format!("original {url} models")),
            ("1", "0", "original original models".to_owned()),
            ("", "0", "original original models".to_owned()),
        ] {
            let output = Command::new("/bin/bash")
                .env_clear()
                .env("HOME", home)
                .env("PATH", format!("{}:/bin:/usr/bin", home.display()))
                .env("ANTIGRAVITY_RESOLVING_ENVIRONMENT", resolving)
                .env("GATEWAY_READY", ready)
                .env("CLOUD_CODE_URL", "original")
                .args([
                    "-c",
                    "set -e; . \"$1\"; printf '%s ' \"$CLOUD_CODE_URL\"; agy models",
                    "test",
                ])
                .arg(profile_path(home).unwrap())
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        }
    }
}
