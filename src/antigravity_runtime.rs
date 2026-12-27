//! Reconcile an already-installed Antigravity native catalog bridge.
//!
//! The native language server consumes the bridge through CLOUD_CODE_URL. Its
//! catalog document and shell-profile handoff belong to the client domain. This
//! runtime only ensures the owned local service answers when that handoff is
//! present.
use anyhow::{Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const PORT: u16 = 50999;
const ENV_START: &str = "# >>> young-router Antigravity native catalog >>>";
const ENV_END: &str = "# <<< young-router Antigravity native catalog <<<";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub enabled: bool,
    pub service: String,
}

fn bridge_root() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let bundle = executable.parent()?;
    let bundled = bundle.join("../Resources/antigravity-bridge");
    if bundled.join("scripts/desktop-service.mjs").is_file() {
        return Some(bundled);
    }
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/antigravity-bridge");
    source
        .join("scripts/desktop-service.mjs")
        .is_file()
        .then_some(source)
}

fn node(root: &Path) -> PathBuf {
    for candidate in [
        root.parent().map(|p| p.join("runtime/bin/node")),
        root.parent()
            .map(|p| p.join("../Resources/runtime/bin/node")),
        std::env::var_os("YOUNG_ROUTER_ANTIGRAVITY_NODE").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    {
        if candidate.is_file() {
            return candidate;
        }
    }
    #[cfg(target_os = "macos")]
    for path in ["/opt/homebrew/bin/node", "/usr/local/bin/node"] {
        if Path::new(path).is_file() {
            return PathBuf::from(path);
        }
    }
    #[cfg(target_os = "windows")]
    for variable in ["ProgramFiles", "APPDATA"] {
        if let Some(root) = std::env::var_os(variable) {
            let path = PathBuf::from(root).join("nodejs/node.exe");
            if path.is_file() {
                return path;
            }
        }
    }
    PathBuf::from("node")
}

#[cfg(target_os = "macos")]
fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\"', "&quot;")
        .replace("'", "&apos;")
}

#[cfg(target_os = "macos")]
fn launch_agent(home: &Path, root: &Path, port: u16, enabled: bool) -> Result<()> {
    use std::process::Stdio;
    const LABEL: &str = "com.youngrouter.antigravity.native-catalog";
    let path = home
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"));
    let uid = unsafe { libc::getuid() };
    let service = format!("gui/{uid}/{LABEL}");
    if !enabled {
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &service])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    let executable = node(root);
    let script = root.join("scripts/desktop-service.mjs");
    let data = home.join(".gemini/antigravity");
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>{LABEL}</string><key>ProgramArguments</key><array><string>{}</string><string>{}</string><string>start</string><string>--port</string><string>{port}</string><string>--data-dir</string><string>{}</string></array><key>RunAtLoad</key><true/><key>ProcessType</key><string>Background</string></dict></plist>\n",
        xml(&executable.to_string_lossy()),
        xml(&script.to_string_lossy()),
        xml(&data.to_string_lossy())
    );
    fs::create_dir_all(path.parent().context("LaunchAgent path has no parent")?)?;
    fs::write(&path, plist)?;
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let status = Command::new("/bin/launchctl")
        .args(["bootstrap", &format!("gui/{uid}")])
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    anyhow::ensure!(
        status.success(),
        "Could not register the Antigravity bridge at login"
    );
    Ok(())
}

fn command(root: &Path, data: &Path, port: u16, operation: &str) -> Result<String> {
    let output = Command::new(node(root))
        .arg(root.join("scripts/desktop-service.mjs"))
        .arg(operation)
        .arg("--port")
        .arg(port.to_string())
        .arg("--data-dir")
        .arg(data)
        .current_dir(root)
        .output()
        .context("run Antigravity bridge service command")?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        anyhow::bail!(if detail.is_empty() {
            "Antigravity bridge service command failed".to_owned()
        } else {
            detail
        });
    }
    String::from_utf8(output.stdout).context("Antigravity bridge returned invalid text")
}

fn port_path(data: &Path) -> PathBuf {
    data.join("native_catalog.port")
}

fn preferred_port(data: &Path) -> u16 {
    fs::read_to_string(port_path(data))
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .filter(|port: &u16| *port > 0)
        .unwrap_or(PORT)
}

fn available_port(data: &Path) -> Result<u16> {
    let preferred = preferred_port(data);
    if std::net::TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
        return Ok(preferred);
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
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

fn update_profile(home: &Path, port: u16, enable: bool) -> Result<()> {
    let path = profile_path(home)?;
    let before = fs::read_to_string(&path).unwrap_or_default();
    let cleaned = without_profile_block(&before);
    let after = if enable {
        format!(
            "{}\n\n{}\nif [ -n \"$ANTIGRAVITY_RESOLVING_ENVIRONMENT\" ]; then\n  case \"$(command curl -s -m 1 --noproxy '*' -o /dev/null -w '%{{http_code}}' http://127.0.0.1:{port}/_addon/health 2>/dev/null)\" in\n    200|401) export CLOUD_CODE_URL=http://127.0.0.1:{port} ;;\n  esac\nfi\n{}\n",
            cleaned.trim_end(),
            ENV_START,
            ENV_END
        )
    } else {
        cleaned
    };
    if after == before {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, after)?;
    Ok(())
}

pub fn install_native(
    home: &Path,
    listing: &serde_json::Value,
    base_url: &str,
    api_key: &str,
) -> Result<Status> {
    anyhow::ensure!(client_installed(home), "Antigravity is not installed");
    let root = bridge_root().context("Antigravity native bridge resources are unavailable")?;
    let data = home.join(".gemini/antigravity");
    let entries = crate::antigravity_bridge::project(listing, base_url, api_key);
    anyhow::ensure!(
        !entries.is_empty(),
        "Young Router exposes no models for Antigravity"
    );
    let path = crate::antigravity_bridge::data_path(home);
    let prior_port = fs::read(port_path(&data)).ok();
    let prior_port_number = prior_port
        .as_ref()
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(PORT);
    let port = available_port(&data)?;
    let prior_models = fs::read(&path).ok();
    let prior_marker = data.join("native_catalog.on").is_file();
    let profile = profile_path(home)?;
    let prior_profile = fs::read(&profile).ok();
    command(&root, &data, port, "stop")?;
    crate::antigravity_bridge::write(&path, &entries).map_err(anyhow::Error::msg)?;
    fs::create_dir_all(&data)?;
    fs::write(data.join("native_catalog.on"), b"1\n")?;
    fs::write(port_path(&data), port.to_string())?;
    if let Err(error) = update_profile(home, port, true)
        .and_then(|_| command(&root, &data, port, "start").map(|_| ()))
        .and_then(|_| {
            #[cfg(target_os = "macos")]
            if std::env::var_os("YOUNG_ROUTER_ANTIGRAVITY_PROFILE").is_none() {
                launch_agent(home, &root, port, true)?;
            }
            Ok(())
        })
    {
        let _ = command(&root, &data, port, "stop");
        let _ = update_profile(home, port, false);
        #[cfg(target_os = "macos")]
        if std::env::var_os("YOUNG_ROUTER_ANTIGRAVITY_PROFILE").is_none() {
            let _ = launch_agent(home, &root, port, false);
        }
        match prior_models {
            Some(previous) => {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&path, previous);
            }
            None => {
                let _ = fs::remove_file(&path);
            }
        }
        if prior_marker {
            let _ = fs::write(port_path(&data), prior_port_number.to_string());
            let _ = fs::write(data.join("native_catalog.on"), b"1\n");
            if let Some(previous) = &prior_profile {
                if let Some(parent) = profile.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&profile, previous);
            }
            let _ = command(&root, &data, prior_port_number, "start");
        } else {
            let _ = fs::remove_file(data.join("native_catalog.on"));
            let _ = fs::remove_file(port_path(&data));
        }
        if let Some(previous) = prior_profile {
            if let Some(parent) = profile.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(profile, previous);
        } else {
            let _ = fs::remove_file(profile);
        }
        return Err(error);
    }
    Ok(Status {
        enabled: true,
        service: "running".into(),
    })
}

pub fn remove_native(home: &Path) -> Result<Status> {
    let data = home.join(".gemini/antigravity");
    let port = preferred_port(&data);
    #[cfg(target_os = "macos")]
    if let Some(root) = bridge_root() {
        launch_agent(home, &root, port, false)?;
    }
    update_profile(home, port, false)?;
    if let Some(root) = bridge_root() {
        let raw = command(&root, &data, port, "stop")?;
        anyhow::ensure!(
            serde_json::from_str::<serde_json::Value>(&raw)
                .is_ok_and(|value| value["status"] == "stopped"),
            "Antigravity bridge did not stop"
        );
    }
    let path = crate::antigravity_bridge::data_path(home);
    crate::antigravity_bridge::remove(&path).map_err(anyhow::Error::msg)?;
    let _ = fs::remove_file(port_path(&data));
    Ok(Status {
        enabled: false,
        service: "stopped".into(),
    })
}

pub fn reconcile(home: &Path) -> Status {
    let data = home.join(".gemini/antigravity");
    if !data.join("native_catalog.on").is_file() {
        return Status {
            enabled: false,
            service: "unknown".into(),
        };
    }
    let Some(root) = bridge_root() else {
        return Status {
            enabled: true,
            service: "unavailable".into(),
        };
    };
    let port = preferred_port(&data);
    let service = match command(&root, &data, port, "status") {
        Ok(raw)
            if serde_json::from_str::<serde_json::Value>(&raw)
                .is_ok_and(|v| v["status"] == "running") =>
        {
            "running"
        }
        _ => match command(&root, &data, port, "start") {
            Ok(raw)
                if serde_json::from_str::<serde_json::Value>(&raw)
                    .is_ok_and(|v| v["status"] == "running") =>
            {
                "running"
            }
            _ => "stopped",
        },
    };
    Status {
        enabled: true,
        service: service.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
