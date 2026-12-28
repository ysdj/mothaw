use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub(crate) const RUNTIME_DIRECTORY: &str = ".litellm-runtime";

static INSTALL_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Fix the installation root for the running process.
///
/// Runtime data belongs to one installation, not to whichever config file was
/// passed with --config. Fixing it once at startup keeps cache and state files
/// from following a source-tree example config back into the repository.
pub(crate) fn configure(root: PathBuf) {
    let _ = INSTALL_ROOT.set(root);
}

pub(crate) fn configured_install_root() -> Option<PathBuf> {
    INSTALL_ROOT.get().cloned()
}

/// The installation root that owns this configuration document.
///
/// Production calls configure from main, so --config may point anywhere
/// without moving runtime data. Direct callers (and unit tests) keep the
/// original config-relative rule when no process root has been configured.
pub(crate) fn install_root(config: &Path) -> PathBuf {
    resolve_install_root(INSTALL_ROOT.get().map(PathBuf::as_path), config)
}

fn resolve_install_root(configured: Option<&Path>, config: &Path) -> PathBuf {
    if let Some(root) = configured {
        return root.to_path_buf();
    }
    let parent = config.parent().unwrap_or_else(|| Path::new("."));
    if parent
        .file_name()
        .is_some_and(|name| name == RUNTIME_DIRECTORY)
    {
        parent.parent().unwrap_or(parent).to_path_buf()
    } else {
        parent.to_path_buf()
    }
}

pub(crate) fn runtime_directory(config: &Path) -> PathBuf {
    install_root(config).join(RUNTIME_DIRECTORY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_root_wins_over_the_config_location() {
        let configured = Path::new("/srv/young-router");
        let config = Path::new("/workspace/config.example.yaml");
        assert_eq!(
            resolve_install_root(Some(configured), config),
            PathBuf::from("/srv/young-router")
        );
    }

    #[test]
    fn config_beside_a_source_checkout_stays_scoped_to_its_parent() {
        let config = Path::new("/workspace/config.example.yaml");
        assert_eq!(
            resolve_install_root(None, config),
            PathBuf::from("/workspace")
        );
    }

    #[test]
    fn runtime_directory_configs_resolve_to_the_install_root() {
        let config = Path::new("/srv/young-router/.litellm-runtime/config.yaml");
        assert_eq!(
            resolve_install_root(None, config),
            PathBuf::from("/srv/young-router")
        );
        assert_eq!(
            resolve_install_root(None, Path::new("/srv/young-router/.litellm-runtime")),
            PathBuf::from("/srv/young-router")
        );
    }
}
