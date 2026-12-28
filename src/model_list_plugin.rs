use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const NAME: &str = "model-list-plugin";
const PLUGIN_ID: &str = "model-list-plugin@model-list-plugin";

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn host_enabled(row: &Value) -> bool {
    row.get("enabled").is_none_or(truthy)
}

fn locate(host: &str, home: &Path) -> Option<PathBuf> {
    if host == "codex"
        && let Some(path) = crate::native_codex_catalog::candidates().into_iter().next()
    {
        return Some(path);
    }
    let binary = if host == "codex" { "codex" } else { "claude" };
    if let Some(path) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(binary))
        .find(|path| path.is_file())
    {
        return Some(path);
    }
    let dirs = if cfg!(target_os = "windows") {
        vec![
            home.join(".local/bin"),
            std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join("npm"),
        ]
    } else {
        vec![
            home.join(".local/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ]
    };
    for dir in dirs {
        let path = dir.join(if cfg!(target_os = "windows") {
            format!("{binary}.exe")
        } else {
            binary.to_owned()
        });
        if path.is_file() {
            return Some(path);
        }
    }
    #[cfg(target_os = "macos")]
    if host == "claude" {
        let root = home.join("Library/Application Support/Claude-3p/claude-code");
        if let Ok(entries) = std::fs::read_dir(root) {
            let mut versions = entries
                .flatten()
                .filter_map(|entry| {
                    let meta = entry.metadata().ok()?;
                    meta.is_dir()
                        .then_some((meta.modified().ok()?, entry.path()))
                })
                .collect::<Vec<_>>();
            versions.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, version) in versions {
                if let Ok(bundles) = std::fs::read_dir(version) {
                    for bundle in bundles.flatten() {
                        let candidate = bundle.path().join("claude.app/Contents/MacOS/claude");
                        if candidate.is_file() {
                            return Some(candidate);
                        }
                    }
                }
            }
        }
    }
    None
}

fn run(binary: &Path, args: &[&str], home: &Path) -> Result<String, String> {
    let output = Command::new(binary)
        .args(args)
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .map_err(|_| "Could not start the client plugin manager".to_owned())?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            "The client plugin command failed".to_owned()
        } else {
            detail.chars().take(500).collect()
        });
    }
    String::from_utf8(output.stdout)
        .map_err(|_| "The client plugin manager returned invalid text".to_owned())
}

fn installed_row(host: &str, list: &Value) -> Option<Value> {
    let entries = if host == "codex" {
        list["installed"].as_array()?
    } else {
        list.as_array()?
    };
    entries
        .iter()
        .find(|row| {
            (row["pluginId"].as_str().or_else(|| row["id"].as_str()) == Some(PLUGIN_ID))
                && (host != "claude" || row["scope"] == "user")
        })
        .cloned()
}

fn plugin_binary(host: &str, row: &Value, home: &Path) -> Option<PathBuf> {
    let root = if host == "claude" {
        PathBuf::from(row["installPath"].as_str()?)
    } else {
        let codex_home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        codex_home
            .join("plugins/cache")
            .join(NAME)
            .join(NAME)
            .join(row["version"].as_str()?)
    };
    Some(root.join("bin").join(if cfg!(target_os = "windows") {
        format!("{NAME}.exe")
    } else {
        NAME.to_owned()
    }))
}

fn status(host: &str, cli: &Path, home: &Path) -> Result<Value, String> {
    let listing = run(cli, &["plugin", "list", "--json"], home)?;
    let data: Value = serde_json::from_str(&listing)
        .map_err(|_| "The client returned an invalid plugin list".to_owned())?;
    let Some(row) = installed_row(host, &data) else {
        return Ok(json!({"installed":false,"available":true,"enabled":false}));
    };
    let binary = plugin_binary(host, &row, home)
        .ok_or_else(|| "The installed plugin path is unavailable".to_owned())?;
    let output = run(&binary, &["status", "--host", host], home)?;
    let state: Value = serde_json::from_str(&output)
        .map_err(|_| "The plugin returned an invalid status".to_owned())?;
    let host_enabled = host_enabled(&row);
    let enabled = host_enabled && state["enabled"] == true && state["targets"][host] == true;
    Ok(json!({
        "installed":true, "available":true, "enabled":enabled, "host_enabled":host_enabled,
        "version":row["version"].as_str().unwrap_or(""),
        "last_sync":state["lastSyncAtByTarget"][host].as_str().unwrap_or(""),
        "last_error":state["lastErrorByHost"][host].as_str().unwrap_or(""),
        "last_update_error":state["lastUpdateErrorByHost"][host].as_str().unwrap_or("")
    }))
}

fn run_plugin(host: &str, cli: &Path, home: &Path, operation: &str) -> Result<Value, String> {
    if operation == "status" {
        return status(host, cli, home);
    }
    let listing = run(cli, &["plugin", "list", "--json"], home)?;
    let data: Value = serde_json::from_str(&listing)
        .map_err(|_| "The client returned an invalid plugin list".to_owned())?;
    let mut row = installed_row(host, &data);
    if operation == "takeover" {
        if host != "claude" {
            return Err("Takeover is only available for Claude Code".into());
        }
        if row.is_none() {
            let installed = run_plugin(host, cli, home, "install")?;
            if installed["installed"] != true {
                return Err("The model-list plugin did not install".into());
            }
            let listing = run(cli, &["plugin", "list", "--json"], home)?;
            let data: Value = serde_json::from_str(&listing)
                .map_err(|_| "The client returned an invalid plugin list".to_owned())?;
            row = installed_row(host, &data);
            if row.is_none() {
                return Err("The model-list plugin is not installed".into());
            }
        }
        let current = status(host, cli, home)?;
        if !current["host_enabled"].as_bool().unwrap_or(false)
            || !current["enabled"].as_bool().unwrap_or(false)
        {
            run_plugin(host, cli, home, "enable")?;
        }
        let listing = run(cli, &["plugin", "list", "--json"], home)?;
        let data: Value = serde_json::from_str(&listing)
            .map_err(|_| "The client returned an invalid plugin list".to_owned())?;
        let row = installed_row(host, &data)
            .ok_or_else(|| "The model-list plugin is not installed".to_owned())?;
        let binary = plugin_binary(host, &row, home)
            .ok_or_else(|| "The installed plugin path is unavailable".to_owned())?;
        let _ = run(&binary, &["sync", "--host", host], home);
        return status(host, cli, home);
    }
    if operation == "install" && row.is_none() {
        let source = std::env::var("MODEL_LIST_PLUGIN_MARKETPLACE")
            .unwrap_or_else(|_| "ysdj/model-list-plugin".into());
        if host == "codex" {
            let market = run(cli, &["plugin", "marketplace", "list", "--json"], home)?;
            let market: Value = serde_json::from_str(&market)
                .map_err(|_| "The client returned an invalid marketplace list".to_owned())?;
            if !market["marketplaces"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["name"] == NAME))
            {
                run(cli, &["plugin", "marketplace", "add", &source], home)?;
            }
            run(cli, &["plugin", "add", PLUGIN_ID], home)?;
        } else {
            run(
                cli,
                &[
                    "plugin",
                    "install",
                    NAME,
                    "--marketplace",
                    &source,
                    "--scope",
                    "user",
                ],
                home,
            )?;
        }
        row = installed_row(
            host,
            &serde_json::from_str(&run(cli, &["plugin", "list", "--json"], home)?)
                .map_err(|_| "The client returned an invalid plugin list".to_owned())?,
        );
    }
    if operation == "uninstall" {
        if let Some(row) = row {
            if let Some(binary) = plugin_binary(host, &row, home) {
                run(&binary, &["uninstall"], home)?;
            }
            run(
                cli,
                &[
                    "plugin",
                    if host == "codex" {
                        "remove"
                    } else {
                        "uninstall"
                    },
                    PLUGIN_ID,
                ],
                home,
            )?;
        }
        return status(host, cli, home);
    }
    let row = row.ok_or_else(|| "Install model-list-plugin first".to_owned())?;
    let binary = plugin_binary(host, &row, home)
        .ok_or_else(|| "The installed plugin path is unavailable".to_owned())?;
    if operation == "install" {
        if !host_enabled(&row) {
            if host == "codex" {
                run(cli, &["plugin", "add", PLUGIN_ID], home)?;
            } else {
                run(
                    cli,
                    &["plugin", "enable", PLUGIN_ID, "--scope", "user"],
                    home,
                )?;
            }
        }
        run(&binary, &["install", "--host", host], home)?;
        run(&binary, &["enable", "--host", host, "--defer"], home)?;
        let _ = run(&binary, &["sync", "--host", host], home);
        return status(host, cli, home);
    }
    if operation == "enable" || operation == "disable" {
        if operation == "enable" && !host_enabled(&row) {
            if host == "codex" {
                run(cli, &["plugin", "add", PLUGIN_ID], home)?;
            } else {
                run(
                    cli,
                    &["plugin", "enable", PLUGIN_ID, "--scope", "user"],
                    home,
                )?;
            }
        }
        run(&binary, &[operation, "--host", host], home)?;
    } else if operation == "sync" {
        run(&binary, &["sync", "--host", host], home)?;
    } else {
        return Err("Invalid model-list-plugin request".into());
    }
    status(host, cli, home)
}

pub fn manage(home: &Path, host: &str, operation: &str) -> Result<Value, String> {
    if !matches!(host, "codex" | "claude")
        || !matches!(
            operation,
            "status" | "install" | "uninstall" | "enable" | "disable" | "sync" | "takeover"
        )
    {
        return Err("Invalid model-list-plugin request".into());
    }
    let Some(cli) = locate(host, home) else {
        return if operation == "status" {
            Ok(json!({"installed":false,"available":false,"enabled":false}))
        } else {
            Err(format!("{host} is unavailable"))
        };
    };
    run_plugin(host, &cli, home, operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    fn executable(path: &Path, script: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[test]
    fn accepts_only_supported_hosts_and_operations() {
        let home = Path::new("/tmp");
        assert!(manage(home, "other", "status").is_err());
        assert!(manage(home, "codex", "launch").is_err());
    }
    #[test]
    fn finds_the_codex_user_plugin_in_a_cli_response() {
        let result = installed_row(
            "codex",
            &json!({"installed":[
                {"pluginId":"other@other","version":"1"},
                {"pluginId":PLUGIN_ID,"version":"2.4","enabled":false}
            ]}),
        )
        .unwrap();
        assert_eq!(result["version"], "2.4");
        assert_eq!(result["enabled"], false);
        assert!(
            installed_row("claude", &json!([{"pluginId":PLUGIN_ID,"scope":"project"}])).is_none()
        );
    }
    #[test]
    fn host_enablement_uses_the_original_json_truthiness() {
        assert!(host_enabled(&json!({})));
        assert!(host_enabled(&json!({"enabled":true})));
        assert!(host_enabled(&json!({"enabled":1})));
        assert!(host_enabled(&json!({"enabled":"false"})));
        assert!(!host_enabled(&json!({"enabled":false})));
        assert!(!host_enabled(&json!({"enabled":null})));
        assert!(!host_enabled(&json!({"enabled":0})));
        assert!(!host_enabled(&json!({"enabled":""})));
        assert!(!host_enabled(&json!({"enabled":[]})));
        assert!(!host_enabled(&json!({"enabled":{}})));
    }
    #[cfg(unix)]
    #[test]
    fn runs_client_cli_commands_and_reads_their_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("fixture-cli");
        std::fs::write(&executable, "#!/bin/sh\nprintf 'ok'\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(run(&executable, &["--version"], dir.path()).unwrap(), "ok");
    }
    #[cfg(unix)]
    #[test]
    fn status_reads_installed_row_and_plugin_state_from_isolated_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let cli = home.join("codex");
        executable(
            &cli,
            "printf '%s' '{\"installed\":[{\"pluginId\":\"model-list-plugin@model-list-plugin\",\"version\":\"1.2.3\",\"enabled\":true}]}'",
        );
        let plugin = home.join(
            ".codex/plugins/cache/model-list-plugin/model-list-plugin/1.2.3/bin/model-list-plugin",
        );
        executable(
            &plugin,
            "printf '%s' '{\"enabled\":true,\"targets\":{\"codex\":true},\"lastSyncAtByTarget\":{\"codex\":\"now\"}}'",
        );
        let result = run_plugin("codex", &cli, home, "status").unwrap();
        assert_eq!(result["installed"], true);
        assert_eq!(result["enabled"], true);
        assert_eq!(result["version"], "1.2.3");
        assert_eq!(result["last_sync"], "now");
    }
    #[cfg(unix)]
    #[test]
    fn takeover_enables_a_null_host_flag_then_syncs_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let install = home.join("plugin-install");
        let plugin = install.join("bin/model-list-plugin");
        let row = |enabled: Value| {
            json!([{
                "pluginId": PLUGIN_ID,
                "version": "1.0.0",
                "scope": "user",
                "enabled": enabled,
                "installPath": install.to_string_lossy(),
            }])
        };
        std::fs::write(home.join("listing.json"), row(Value::Null).to_string()).unwrap();
        std::fs::write(
            home.join("listing-enabled.json"),
            row(Value::Bool(true)).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("plugin-state.json"),
            r#"{"enabled":true,"targets":{"claude":true},"lastSyncAtByTarget":{"claude":"now"},"lastErrorByHost":{},"lastUpdateErrorByHost":{}}"#,
        )
        .unwrap();
        let cli = home.join("claude");
        executable(
            &cli,
            r#"case "$1 $2" in
  "plugin list") cat listing.json ;;
  "plugin enable")
    printf 'cli %s\n' "$*" >> calls.log
    cp listing-enabled.json listing.json
    ;;
  *) exit 1 ;;
esac"#,
        );
        executable(
            &plugin,
            r#"case "$1" in
  status) cat plugin-state.json ;;
  enable|sync) printf 'plugin %s\n' "$*" >> calls.log ;;
  *) exit 1 ;;
esac"#,
        );

        let result = run_plugin("claude", &cli, home, "takeover").unwrap();

        assert_eq!(result["installed"], true);
        assert_eq!(result["host_enabled"], true);
        assert_eq!(result["enabled"], true);
        let calls = std::fs::read_to_string(home.join("calls.log")).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [
                "cli plugin enable model-list-plugin@model-list-plugin --scope user",
                "plugin enable --host claude",
                "plugin sync --host claude",
            ]
        );
    }
}
