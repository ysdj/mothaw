use anyhow::Result;
use std::{
    ffi::OsString,
    net::SocketAddr,
    path::PathBuf,
    process::Command,
    sync::{Arc, RwLock, atomic::AtomicU8},
};

use crate::config::Config;
pub fn open(
    address: SocketAddr,
    session: String,
    worker: tokio::task::JoinHandle<std::io::Result<()>>,
    endpoint: Option<PathBuf>,
    control: Arc<AtomicU8>,
    restart_args: Vec<OsString>,
    app: crate::Shared,
) -> Result<()> {
    let finished = Arc::new(young_router_ui::DesktopShutdown::default());
    let finish_signal = finished.clone();
    let abort = worker.abort_handle();
    let watcher = tokio::spawn(async move {
        let _ = worker.await;
        finish_signal.finish();
    });
    let result = young_router_ui::run_native(
        format!("http://{address}"),
        session.clone(),
        finished,
        control.clone(),
        #[cfg(target_os = "macos")]
        crate::relay::browser::desktop_host(app.clone(), session),
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()));
    abort.abort();
    watcher.abort();
    if let Some(path) = endpoint {
        let _ = std::fs::remove_file(path);
    }
    if control.load(std::sync::atomic::Ordering::Acquire) == 2 {
        let executable = std::env::current_exe()?;
        let master_key = restart_master_key(&app.config);
        restart_command(executable, restart_args, &master_key).spawn()?;
    }
    result
}

fn restart_master_key(config: &RwLock<Arc<Config>>) -> String {
    config.read().unwrap().key.clone()
}

fn restart_command(executable: PathBuf, args: Vec<OsString>, master_key: &str) -> Command {
    let mut command = Command::new(executable);
    #[cfg(target_os = "macos")]
    command.env_remove(crate::service::handoff::SOCKET_ENV);
    command.args(args);
    // The replacement desktop process is the managed proxy's replacement, and
    // the original hands its key to the child before config parsing so the
    // replaced worker cannot serve a bootstrap window without a credential.
    for (name, value) in restart_environment(master_key) {
        command.env(name, value);
    }
    command
}

fn restart_environment(master_key: &str) -> Vec<(String, String)> {
    vec![("LITELLM_MASTER_KEY".to_owned(), master_key.to_owned())]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_child_receives_the_current_master_key_before_parsing_config() {
        assert_eq!(
            restart_environment("sk-replacement"),
            vec![("LITELLM_MASTER_KEY".to_owned(), "sk-replacement".to_owned())]
        );
    }

    #[test]
    fn restart_reads_the_live_master_key_after_a_config_change() {
        let config = |key: &str| {
            Arc::new(
                Config::parse(&format!(
                    "general_settings:\n  master_key: {key}\nproviders: {{}}\nmodel_list: []\n"
                ))
                .unwrap(),
            )
        };
        let live = RwLock::new(config("sk-at-startup"));
        assert_eq!(restart_master_key(&live), "sk-at-startup");

        *live.write().unwrap() = config("sk-after-edit");
        let key = restart_master_key(&live);
        let command = restart_command(PathBuf::from("/bin/echo"), Vec::new(), &key);
        let child_key = command
            .get_envs()
            .find(|(name, _)| *name == "LITELLM_MASTER_KEY")
            .and_then(|(_, value)| value)
            .unwrap();
        assert_eq!(child_key, "sk-after-edit");
    }
}
