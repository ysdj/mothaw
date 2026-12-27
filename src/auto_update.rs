#[cfg(target_os = "macos")]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod platform {
    use anyhow::{Context, Result, anyhow, bail};
    use futures_util::StreamExt;
    use reqwest::{Client, Url, redirect::Policy};
    use serde::Deserialize;
    use std::{
        collections::{HashMap, HashSet},
        ffi::{CString, OsString},
        fmt, fs,
        mem::size_of,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, PermissionsExt},
        },
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::{io::AsyncWriteExt, sync::watch};
    use uuid::Uuid;

    const REPOSITORY: &str = "ysdj/young-router";
    const USER_AGENT: &str = "Young-Router-Auto-Updater";
    const UPDATE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
    const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
    const HELPER_WAIT: Duration = Duration::from_secs(5 * 60);
    const STAGED_PREFIX: &str = ".young-router-update-";
    const STAGED_APP: &str = "Young Router.app";

    #[cfg(target_arch = "aarch64")]
    const CURRENT_ARCHITECTURE: &str = "arm64";
    #[cfg(target_arch = "aarch64")]
    const CURRENT_CPU_TYPE: u32 = 0x0100_000c;
    #[cfg(target_arch = "x86_64")]
    const CURRENT_ARCHITECTURE: &str = "x86_64";
    #[cfg(target_arch = "x86_64")]
    const CURRENT_CPU_TYPE: u32 = 0x0100_0007;

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct ReleaseVersion {
        text: String,
        parts: [u64; 3],
    }

    impl ReleaseVersion {
        fn parse(value: &str) -> Option<Self> {
            let components: Vec<&str> = value.split('.').collect();
            if components.len() != 3 {
                return None;
            }
            let parts = [
                parse_unsigned(components[0])?,
                parse_unsigned(components[1])?,
                parse_unsigned(components[2])?,
            ];
            Some(Self {
                text: value.to_owned(),
                parts,
            })
        }
    }

    impl fmt::Display for ReleaseVersion {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(&self.text)
        }
    }

    impl Ord for ReleaseVersion {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.parts.cmp(&other.parts)
        }
    }

    impl PartialOrd for ReleaseVersion {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    fn parse_unsigned(value: &str) -> Option<u64> {
        if value.is_empty()
            || !value.bytes().all(|byte| byte.is_ascii_digit())
            || (value.len() > 1 && value.starts_with('0'))
        {
            return None;
        }
        value.parse().ok()
    }

    #[derive(Debug, Deserialize)]
    struct Release {
        tag_name: String,
        draft: bool,
        prerelease: bool,
        assets: Vec<ReleaseAsset>,
    }

    #[derive(Debug, Deserialize)]
    struct ReleaseAsset {
        name: String,
        state: String,
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct Update {
        version: ReleaseVersion,
        build: u64,
        url: Url,
    }

    impl Update {
        fn order(&self) -> (&ReleaseVersion, u64) {
            (&self.version, self.build)
        }
    }

    impl Release {
        fn newest(
            releases: &[Self],
            after: (&ReleaseVersion, u64),
            architecture: &str,
        ) -> Option<Update> {
            releases
                .iter()
                .flat_map(|release| release.updates(architecture))
                .filter(|update| update.order() > after)
                .max_by(|left, right| left.order().cmp(&right.order()))
        }

        fn updates(&self, architecture: &str) -> Vec<Update> {
            let version_text = self.tag_name.strip_prefix('v').unwrap_or(&self.tag_name);
            if self.draft || self.prerelease {
                return Vec::new();
            }
            let Some(version) = ReleaseVersion::parse(version_text) else {
                return Vec::new();
            };
            let prefix = format!("young-router-{}-", version.text);
            let suffix = format!("-macos-{architecture}.zip");
            self.assets
                .iter()
                .filter_map(|asset| {
                    if asset.state != "uploaded"
                        || !asset.name.starts_with(&prefix)
                        || !asset.name.ends_with(&suffix)
                        || asset.name.len() <= prefix.len() + suffix.len()
                    {
                        return None;
                    }
                    let build_text = asset.name.strip_prefix(&prefix)?.strip_suffix(&suffix)?;
                    let build = parse_unsigned(build_text)?;
                    if build == 0 {
                        return None;
                    }
                    let url = Url::parse(&format!(
                        "https://github.com/{REPOSITORY}/releases/download/{}/{}",
                        self.tag_name, asset.name
                    ))
                    .ok()?;
                    Some(Update {
                        version: version.clone(),
                        build,
                        url,
                    })
                })
                .collect()
        }
    }

    #[derive(Clone, Debug)]
    struct BundleInfo {
        path: PathBuf,
        values: HashMap<String, String>,
        keys: HashSet<String>,
    }

    impl BundleInfo {
        fn read(bundle: &Path) -> Result<Self> {
            let plist =
                fs::read_to_string(bundle.join("Contents/Info.plist")).with_context(|| {
                    format!(
                        "cannot read {}",
                        bundle.join("Contents/Info.plist").display()
                    )
                })?;
            Self::parse(bundle, &plist)
        }

        fn parse(bundle: &Path, plist: &str) -> Result<Self> {
            let document = roxmltree::Document::parse(plist).context("invalid Info.plist")?;
            let root = document.root_element();
            if root.tag_name().name() != "plist" {
                bail!("Info.plist has no plist root");
            }
            let dict = root
                .children()
                .find(|node| node.is_element() && node.tag_name().name() == "dict")
                .ok_or_else(|| anyhow!("Info.plist has no top-level dictionary"))?;
            let mut values = HashMap::new();
            let mut keys = HashSet::new();
            let mut children = dict.children().filter(|node| node.is_element());
            while let Some(key_node) = children.next() {
                if key_node.tag_name().name() != "key" {
                    continue;
                }
                let key = key_node.text().unwrap_or_default().to_owned();
                let Some(value_node) = children.next() else {
                    break;
                };
                keys.insert(key.clone());
                if value_node.tag_name().name() == "string"
                    && let Some(text) = value_node.text()
                {
                    values.insert(key, text.to_owned());
                }
            }
            Ok(Self {
                path: bundle.to_path_buf(),
                values,
                keys,
            })
        }

        fn value(&self, key: &str) -> Option<&str> {
            self.values.get(key).map(String::as_str)
        }

        fn is_stable(&self) -> bool {
            self.value("YoungRouterReleaseChannel") == Some("stable")
                && self.value("YoungRouterRouteScheme") == Some("young-router")
                && !self.keys.contains("YoungRouterPreviewProfileRoot")
                && !self.keys.contains("YoungRouterPreviewPort")
        }

        fn executable_path(&self) -> Option<PathBuf> {
            let executable = self.value("CFBundleExecutable")?;
            (!executable.is_empty()).then(|| self.path.join("Contents/MacOS").join(executable))
        }
    }

    #[derive(Clone, Debug)]
    struct InstallContext {
        bundle: PathBuf,
        executable: PathBuf,
        version: ReleaseVersion,
        build: u64,
        bundle_id: String,
    }

    fn bundle_root_from_executable(executable: &Path) -> Option<PathBuf> {
        let macos = executable.parent()?;
        if macos.file_name()? != "MacOS" {
            return None;
        }
        let contents = macos.parent()?;
        if contents.file_name()? != "Contents" {
            return None;
        }
        contents.parent().map(Path::to_path_buf)
    }

    fn current_install_context() -> Result<InstallContext> {
        let current = std::env::current_exe().context("cannot locate running executable")?;
        let bundle = bundle_root_from_executable(&current)
            .ok_or_else(|| anyhow!("running executable is not inside an application bundle"))?;
        install_context(&bundle)
    }

    fn install_context(bundle: &Path) -> Result<InstallContext> {
        let metadata = fs::symlink_metadata(bundle)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            bail!("installed application bundle is invalid");
        }
        let info = BundleInfo::read(bundle)?;
        if !info.is_stable() || !bundle_can_update(bundle) {
            bail!("installed bundle is not eligible for stable updates");
        }
        let version = ReleaseVersion::parse(
            info.value("CFBundleShortVersionString")
                .ok_or_else(|| anyhow!("CFBundleShortVersionString is missing"))?,
        )
        .ok_or_else(|| anyhow!("CFBundleShortVersionString is invalid"))?;
        let build = info
            .value("CFBundleVersion")
            .ok_or_else(|| anyhow!("CFBundleVersion is missing"))?
            .parse::<u64>()
            .context("CFBundleVersion is invalid")?;
        let bundle_id = info
            .value("CFBundleIdentifier")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("CFBundleIdentifier is missing"))?
            .to_owned();
        let executable = info
            .executable_path()
            .ok_or_else(|| anyhow!("CFBundleExecutable is missing"))?;
        Ok(InstallContext {
            bundle: bundle.to_path_buf(),
            executable,
            version,
            build,
            bundle_id,
        })
    }

    fn bundle_can_update(bundle: &Path) -> bool {
        let Some(parent) = bundle.parent() else {
            return false;
        };
        writable_directory(parent) && volume_supports_swap_rename(parent)
    }

    fn metro_server_override_present(bundle_id: &str) -> bool {
        Command::new("/usr/bin/defaults")
            .args(["read", bundle_id, "MetroServerURL"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn update_allowed(context: &InstallContext) -> bool {
        !metro_server_override_present(&context.bundle_id) && bundle_can_update(&context.bundle)
    }

    fn writable_directory(path: &Path) -> bool {
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
    }

    fn volume_supports_swap_rename(path: &Path) -> bool {
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let mut attributes: libc::attrlist = unsafe { std::mem::zeroed() };
        attributes.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        attributes.volattr = libc::ATTR_VOL_CAPABILITIES;
        let mut buffer = [0_u8; 128];
        let status = unsafe {
            libc::getattrlist(
                c_path.as_ptr(),
                (&mut attributes as *mut libc::attrlist).cast(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                0,
            )
        };
        if status != 0 {
            return false;
        }
        let length = u32::from_ne_bytes(buffer[..4].try_into().unwrap()) as usize;
        if length < 4 + size_of::<libc::vol_capabilities_attr_t>() {
            return false;
        }
        let capabilities = unsafe {
            std::ptr::read_unaligned(
                buffer
                    .as_ptr()
                    .add(4)
                    .cast::<libc::vol_capabilities_attr_t>(),
            )
        };
        let index = libc::VOL_CAPABILITIES_INTERFACES;
        capabilities.valid[index] & libc::VOL_CAP_INT_RENAME_SWAP != 0
            && capabilities.capabilities[index] & libc::VOL_CAP_INT_RENAME_SWAP != 0
    }

    fn executable_architectures(path: &Path) -> Result<Vec<u32>> {
        use std::io::Read;

        let mut file = fs::File::open(path)?;
        let mut header = [0_u8; 4096];
        let length = file.read(&mut header)?;
        parse_executable_architectures(&header[..length])
    }

    fn parse_executable_architectures(header: &[u8]) -> Result<Vec<u32>> {
        let length = header.len();
        if length < 8 {
            bail!("executable is too short");
        }
        let magic = u32::from_be_bytes(header[..4].try_into().unwrap());
        match magic {
            0xcafe_babe | 0xcafe_babf => {
                let count = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
                let width = if magic == 0xcafe_babf { 32 } else { 20 };
                if count == 0 || 8 + count.saturating_mul(width) > length {
                    bail!("invalid universal executable header");
                }
                let mut architectures = Vec::with_capacity(count);
                for index in 0..count {
                    let start = 8 + index * width;
                    architectures.push(u32::from_be_bytes(
                        header[start..start + 4].try_into().unwrap(),
                    ));
                }
                Ok(architectures)
            }
            0xbeba_feca | 0xbfba_feca => {
                let count = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
                let width = if magic == 0xbfba_feca { 32 } else { 20 };
                if count == 0 || 8 + count.saturating_mul(width) > length {
                    bail!("invalid universal executable header");
                }
                let mut architectures = Vec::with_capacity(count);
                for index in 0..count {
                    let start = 8 + index * width;
                    architectures.push(u32::from_le_bytes(
                        header[start..start + 4].try_into().unwrap(),
                    ));
                }
                Ok(architectures)
            }
            0xfeed_facf | 0xfeed_face => {
                Ok(vec![u32::from_be_bytes(header[4..8].try_into().unwrap())])
            }
            0xcffa_edfe | 0xcefa_edfe => {
                Ok(vec![u32::from_le_bytes(header[4..8].try_into().unwrap())])
            }
            _ => bail!("executable is not a supported Mach-O file"),
        }
    }

    fn redirect_allowed(original: &Url, target: &Url) -> bool {
        let host = target.host_str().unwrap_or_default();
        original.host_str() == Some("github.com")
            && target.scheme() == "https"
            && matches!(
                host,
                "release-assets.githubusercontent.com" | "objects.githubusercontent.com"
            )
    }

    fn build_client() -> Result<Client> {
        Client::builder()
            .redirect(Policy::custom(|attempt| {
                let original = attempt.previous().first().unwrap_or_else(|| attempt.url());
                if redirect_allowed(original, attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .connect_timeout(REQUEST_TIMEOUT)
            .timeout(DOWNLOAD_TIMEOUT)
            .user_agent(USER_AGENT)
            .build()
            .context("cannot build update HTTP client")
    }

    async fn newest_update(
        client: &Client,
        after: (&ReleaseVersion, u64),
        architecture: &str,
    ) -> Result<Option<Update>> {
        const PAGE_SIZE: usize = 100;
        let mut page = 1_usize;
        let mut latest: Option<Update> = None;
        loop {
            let url = format!(
                "https://api.github.com/repos/{REPOSITORY}/releases?per_page={PAGE_SIZE}&page={page}"
            );
            let response = client
                .get(url)
                .header("Accept", "application/vnd.github+json")
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await
                .context("update release request failed")?;
            if response.status().as_u16() != 200 {
                bail!("update release request returned HTTP {}", response.status());
            }
            let releases: Vec<Release> = response
                .json()
                .await
                .context("update release response was invalid")?;
            let baseline = latest.as_ref().map(Update::order).unwrap_or(after);
            if let Some(newer) = Release::newest(&releases, baseline, architecture) {
                latest = Some(newer);
            }
            if releases.len() < PAGE_SIZE {
                return Ok(latest);
            }
            page += 1;
        }
    }

    async fn download_update(client: &Client, url: &Url, archive: &Path) -> Result<()> {
        let response = client
            .get(url.clone())
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .context("update download failed")?;
        if response.status().as_u16() != 200 {
            bail!("update download returned HTTP {}", response.status());
        }
        let mut file = tokio::fs::File::create(archive)
            .await
            .context("cannot create update download")?;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("update download interrupted")?;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(())
    }

    #[derive(Clone)]
    struct StagedUpdate {
        installed: PathBuf,
        directory: PathBuf,
        id: Uuid,
    }

    impl StagedUpdate {
        fn new(installed: &Path, id: Uuid) -> Self {
            let directory = installed
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("{STAGED_PREFIX}{id}"));
            Self {
                installed: installed.to_path_buf(),
                directory,
                id,
            }
        }

        fn app(&self) -> PathBuf {
            self.directory.join(STAGED_APP)
        }

        fn prepare(&self, archive: &Path, update: &Update, bundle_id: &str) -> Result<()> {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder
                .create(&self.directory)
                .with_context(|| format!("cannot create {}", self.directory.display()))?;
            let result = (|| {
                run_tool(
                    Path::new("/usr/bin/ditto"),
                    &[
                        OsString::from("-x"),
                        OsString::from("-k"),
                        archive.as_os_str().to_owned(),
                        self.directory.as_os_str().to_owned(),
                    ],
                )?;
                let app = self.app();
                let metadata = fs::symlink_metadata(&app)?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    bail!("staged update bundle is invalid");
                }
                let info = BundleInfo::read(&app)?;
                let executable = info
                    .executable_path()
                    .filter(|path| executable_file(path))
                    .ok_or_else(|| anyhow!("staged update executable is missing"))?;
                if !info.is_stable()
                    || info.value("CFBundleIdentifier") != Some(bundle_id)
                    || info.value("CFBundleShortVersionString")
                        != Some(update.version.text.as_str())
                    || info.value("CFBundleVersion") != Some(update.build.to_string().as_str())
                {
                    bail!("staged update bundle metadata is invalid");
                }
                if !executable_architectures(&executable)?.contains(&CURRENT_CPU_TYPE) {
                    bail!("staged update architecture is incompatible");
                }
                run_tool(
                    Path::new("/usr/bin/codesign"),
                    &[
                        OsString::from("--verify"),
                        OsString::from("--deep"),
                        OsString::from("--strict"),
                        app.as_os_str().to_owned(),
                    ],
                )?;
                Ok(())
            })();
            if result.is_err() {
                self.discard();
            }
            result
        }

        fn discard(&self) {
            let _ = fs::remove_dir_all(&self.directory);
        }

        fn launch_helper(&self, executable: &Path, parent_pid: u32) -> Result<()> {
            Command::new(executable)
                .arg("--install-stable-update")
                .arg(self.id.to_string())
                .arg(parent_pid.to_string())
                .stdin(Stdio::null())
                .spawn()
                .context("cannot launch update helper")?;
            Ok(())
        }

        fn replace(&self, mut relaunch: impl FnMut(&Path) -> Result<()>) -> Result<()> {
            let mut discard = true;
            let result = (|| {
                if let Err(error) = self.exchange() {
                    let _ = relaunch(&self.installed);
                    return Err(error);
                }
                if let Err(error) = relaunch(&self.installed) {
                    if let Err(rollback) = self.exchange() {
                        discard = false;
                        let _ = relaunch(&self.installed);
                        return Err(anyhow!(
                            "update launch failed ({error:#}); rollback failed ({rollback:#})"
                        ));
                    }
                    relaunch(&self.installed)?;
                    return Err(error);
                }
                Ok(())
            })();
            if discard {
                self.discard();
            }
            result
        }

        fn exchange(&self) -> Result<()> {
            let from = CString::new(self.installed.as_os_str().as_bytes())
                .context("installed bundle path contains NUL")?;
            let to = CString::new(self.app().as_os_str().as_bytes())
                .context("staged bundle path contains NUL")?;
            let status = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
            if status != 0 {
                bail!(
                    "cannot swap application bundles: {}",
                    std::io::Error::last_os_error()
                );
            }
            Ok(())
        }
    }

    fn executable_file(path: &Path) -> bool {
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }

    fn run_tool(path: &Path, arguments: &[OsString]) -> Result<()> {
        let status = Command::new(path)
            .args(arguments)
            .status()
            .with_context(|| format!("cannot run {}", path.display()))?;
        if !status.success() {
            bail!("{} exited with {}", path.display(), status);
        }
        Ok(())
    }

    struct HelperRequest {
        id: Uuid,
        parent_pid: i32,
    }

    fn parse_standard_uuid(value: &str) -> Option<Uuid> {
        if value.len() != 36 {
            return None;
        }
        let bytes = value.as_bytes();
        for (index, byte) in bytes.iter().copied().enumerate() {
            let valid = if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            };
            if !valid {
                return None;
            }
        }
        Uuid::parse_str(value).ok()
    }

    fn parse_helper_args(arguments: &[OsString]) -> Option<Result<HelperRequest, i32>> {
        if arguments.len() != 4
            || arguments.get(1).and_then(|value| value.to_str()) != Some("--install-stable-update")
        {
            return None;
        }
        let id = match arguments
            .get(2)
            .and_then(|value| value.to_str())
            .and_then(parse_standard_uuid)
        {
            Some(id) => id,
            None => return Some(Err(1)),
        };
        let parent_pid = match arguments
            .get(3)
            .and_then(|value| value.to_str())
            .and_then(|value| value.parse::<i32>().ok())
        {
            Some(pid) if pid > 1 => pid,
            _ => return Some(Err(1)),
        };
        Some(Ok(HelperRequest { id, parent_pid }))
    }

    pub(crate) fn handle_helper_invocation() -> Option<i32> {
        let request = match parse_helper_args(&std::env::args_os().collect::<Vec<_>>())? {
            Ok(request) => request,
            Err(code) => return Some(code),
        };
        Some(run_helper(request))
    }

    fn run_helper(request: HelperRequest) -> i32 {
        let Ok(executable) = std::env::current_exe() else {
            return 1;
        };
        let Some(installed) = bundle_root_from_executable(&executable) else {
            return 1;
        };
        let parent = unsafe { libc::getppid() };
        if parent != request.parent_pid && parent != 1 {
            return 1;
        }
        let staged = StagedUpdate::new(&installed, request.id);
        let deadline = Instant::now() + HELPER_WAIT;
        while unsafe { libc::getppid() } == request.parent_pid {
            if Instant::now() >= deadline {
                staged.discard();
                return 1;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        match staged.replace(relaunch_bundle) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("auto-update: {error:#}");
                1
            }
        }
    }

    fn relaunch_bundle(app: &Path) -> Result<()> {
        let status = Command::new("/usr/bin/open")
            .arg("-n")
            .arg(app)
            .status()
            .context("cannot relaunch application")?;
        if !status.success() {
            bail!("open exited with {status}");
        }
        Ok(())
    }

    pub(crate) struct AutoUpdater {
        stop: Option<watch::Sender<bool>>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }

    impl AutoUpdater {
        pub(crate) fn start(runtime: PathBuf, terminate: Arc<dyn Fn() + Send + Sync>) -> Self {
            let context = match current_install_context() {
                Ok(context) => context,
                Err(_) => {
                    return Self {
                        stop: None,
                        tasks: Vec::new(),
                    };
                }
            };
            let disabled = runtime.join("auto-update.disabled");
            let monitor_disabled = disabled.clone();
            let (stop_tx, stop_rx) = watch::channel(false);
            let (enabled_tx, enabled_rx) = watch::channel(false);
            let mut monitor_stop = stop_rx.clone();
            let monitor = tokio::spawn(async move {
                let mut previous = None;
                loop {
                    let enabled = !monitor_disabled.exists();
                    if previous != Some(enabled) {
                        previous = Some(enabled);
                        let _ = enabled_tx.send(enabled);
                    }
                    if *monitor_stop.borrow() {
                        break;
                    }
                    tokio::select! {
                        result = monitor_stop.changed() => {
                            if result.is_err() || *monitor_stop.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
            });
            let mut worker_stop = stop_rx;
            let mut enabled = enabled_rx;
            let worker = tokio::spawn(async move {
                loop {
                    while !*enabled.borrow() {
                        tokio::select! {
                            result = enabled.changed() => {
                                if result.is_err() {
                                    return;
                                }
                            }
                            result = worker_stop.changed() => {
                                if result.is_err() || *worker_stop.borrow() {
                                    return;
                                }
                            }
                        }
                    }
                    let check = run_check(&context, &disabled, &terminate);
                    tokio::pin!(check);
                    let installed = tokio::select! {
                        result = &mut check => match result {
                            Ok(installed) => installed,
                            Err(error) => {
                                eprintln!("auto-update: {error:#}");
                                false
                            }
                        },
                        _ = wait_until_disabled(&mut enabled, &mut worker_stop) => continue,
                    };
                    if installed {
                        return;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(UPDATE_INTERVAL) => {}
                        _ = wait_until_disabled(&mut enabled, &mut worker_stop) => {}
                    }
                }
            });
            Self {
                stop: Some(stop_tx),
                tasks: vec![monitor, worker],
            }
        }
    }

    impl Drop for AutoUpdater {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(true);
            }
            for task in self.tasks.drain(..) {
                task.abort();
            }
        }
    }

    async fn wait_until_disabled(
        enabled: &mut watch::Receiver<bool>,
        stop: &mut watch::Receiver<bool>,
    ) -> bool {
        loop {
            if *stop.borrow() || !*enabled.borrow() {
                return true;
            }
            tokio::select! {
                result = enabled.changed() => {
                    if result.is_err() {
                        return true;
                    }
                }
                result = stop.changed() => {
                    if result.is_err() || *stop.borrow() {
                        return true;
                    }
                }
            }
        }
    }

    async fn run_check(
        context: &InstallContext,
        disabled: &Path,
        terminate: &Arc<dyn Fn() + Send + Sync>,
    ) -> Result<bool> {
        if disabled.is_file() || !update_allowed(context) {
            return Ok(false);
        }
        let client = build_client()?;
        let Some(update) = newest_update(
            &client,
            (&context.version, context.build),
            CURRENT_ARCHITECTURE,
        )
        .await?
        else {
            return Ok(false);
        };
        if disabled.is_file() || !update_allowed(context) {
            return Ok(false);
        }
        let temporary = tempfile::tempdir().context("cannot create update staging area")?;
        let archive = temporary.path().join("update.zip");
        download_update(&client, &update.url, &archive).await?;
        let installed = context.bundle.clone();
        let staged_id = Uuid::new_v4();
        let archive_for_stage = archive.clone();
        let update_for_stage = update.clone();
        let bundle_id = context.bundle_id.clone();
        let staged = tokio::task::spawn_blocking(move || -> Result<StagedUpdate> {
            let staged = StagedUpdate::new(&installed, staged_id);
            staged.prepare(&archive_for_stage, &update_for_stage, &bundle_id)?;
            Ok(staged)
        })
        .await
        .context("update preparation task failed")??;
        if disabled.is_file() || !update_allowed(context) {
            staged.discard();
            return Ok(false);
        }
        if let Err(error) = staged.launch_helper(&context.executable, std::process::id()) {
            staged.discard();
            return Err(error);
        }
        terminate();
        Ok(true)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn release_fixture() -> Vec<Release> {
            serde_json::from_str(
                r#"[
                  {"tag_name":"v5.0.0-dev.1","draft":false,"prerelease":false,"assets":[{"name":"young-router-5.0.0-9-macos-arm64.zip","state":"uploaded"}]},
                  {"tag_name":"v4.0.0","draft":false,"prerelease":true,"assets":[{"name":"young-router-4.0.0-9-macos-arm64.zip","state":"uploaded"}]},
                  {"tag_name":"v3.0.0","draft":true,"prerelease":false,"assets":[{"name":"young-router-3.0.0-9-macos-arm64.zip","state":"uploaded"}]},
                  {"tag_name":"v2.0.0","draft":false,"prerelease":false,"assets":[{"name":"young-router-2.0.0-9-macos-x86_64.zip","state":"uploaded"}]},
                  {"tag_name":"v1.9.1","draft":false,"prerelease":false,"assets":[{"name":"young-router-1.9.1-99-macos-arm64.zip","state":"uploaded"}]},
                  {"tag_name":"v1.10.0","draft":false,"prerelease":false,"assets":[
                    {"name":"young-router-1.10.0-20-macos-arm64.zip","state":"starter"},
                    {"name":"young-router-1.10.0-17-macos-arm64.zip","state":"uploaded"},
                    {"name":"young-router-1.10.0-18-macos-arm64.zip","state":"uploaded"}
                  ]}
                ]"#,
            )
            .unwrap()
        }

        #[test]
        fn release_selection_matches_the_stable_architecture_build_contract() {
            let releases = release_fixture();
            let installed = ReleaseVersion::parse("1.9.1").unwrap();
            let newest = Release::newest(&releases, (&installed, 99), "arm64").unwrap();
            assert_eq!(
                newest.url.path(),
                "/ysdj/young-router/releases/download/v1.10.0/young-router-1.10.0-18-macos-arm64.zip"
            );
            let same = ReleaseVersion::parse("1.10.0").unwrap();
            assert_eq!(
                Release::newest(&releases, (&same, 17), "arm64")
                    .unwrap()
                    .build,
                18
            );
            assert!(Release::newest(&releases, (&same, 18), "arm64").is_none());
            assert_eq!(
                Release::newest(&releases, (&installed, 0), "x86_64")
                    .unwrap()
                    .version
                    .text,
                "2.0.0"
            );
        }

        #[test]
        fn versions_require_three_canonical_numeric_components() {
            for valid in ["0.0.0", "1.9.1", "12.0.304"] {
                assert!(ReleaseVersion::parse(valid).is_some(), "{valid}");
            }
            for invalid in ["", "1.2", "1.2.3.4", "01.2.3", "1.02.3", "1.2.-3", "v1.2.3"] {
                assert!(ReleaseVersion::parse(invalid).is_none(), "{invalid}");
            }
        }

        #[test]
        fn redirects_leave_github_only_for_signed_release_asset_hosts() {
            let github =
                Url::parse("https://github.com/ysdj/young-router/releases/download/v1/app.zip")
                    .unwrap();
            let assets = Url::parse("https://release-assets.githubusercontent.com/object").unwrap();
            let objects = Url::parse("https://objects.githubusercontent.com/object").unwrap();
            let evil = Url::parse("https://github.com.evil.example/object").unwrap();
            let insecure =
                Url::parse("http://release-assets.githubusercontent.com/object").unwrap();
            assert!(redirect_allowed(&github, &assets));
            assert!(redirect_allowed(&github, &objects));
            assert!(!redirect_allowed(&github, &evil));
            assert!(!redirect_allowed(&github, &insecure));
            assert!(!redirect_allowed(&assets, &objects));
        }

        #[test]
        fn bundle_eligibility_requires_stable_channel_scheme_and_no_preview_keys() {
            let plist = |extra: &str| {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
                    <plist version="1.0"><dict>
                    <key>CFBundleIdentifier</key><string>test.bundle</string>
                    <key>CFBundleExecutable</key><string>Fixture</string>
                    <key>CFBundleShortVersionString</key><string>1.9.1</string>
                    <key>CFBundleVersion</key><string>17</string>
                    <key>YoungRouterReleaseChannel</key><string>stable</string>
                    <key>YoungRouterRouteScheme</key><string>young-router</string>
                    {extra}</dict></plist>"#
                )
            };
            let stable = BundleInfo::parse(Path::new("/tmp/Test.app"), &plist("")).unwrap();
            assert!(stable.is_stable());
            assert_eq!(stable.value("CFBundleVersion"), Some("17"));
            assert_eq!(
                stable.executable_path().unwrap(),
                Path::new("/tmp/Test.app/Contents/MacOS/Fixture")
            );
            let preview = BundleInfo::parse(
                Path::new("/tmp/Test.app"),
                &plist("<key>YoungRouterPreviewPort</key><string>9</string>"),
            )
            .unwrap();
            assert!(!preview.is_stable());
            let dev = BundleInfo::parse(
                Path::new("/tmp/Test.app"),
                &plist("").replace("stable", "dev"),
            )
            .unwrap();
            assert!(!dev.is_stable());
        }

        #[test]
        fn helper_arguments_are_parsed_only_for_the_exact_private_contract() {
            let id = Uuid::new_v4();
            let args = vec![
                OsString::from("young-router-rust"),
                OsString::from("--install-stable-update"),
                OsString::from(id.to_string()),
                OsString::from("42"),
            ];
            let parsed = parse_helper_args(&args).unwrap().unwrap();
            assert_eq!(parsed.id, id);
            assert_eq!(parsed.parent_pid, 42);
            assert!(parse_helper_args(&args[..3]).is_none());
            let mut invalid = args.clone();
            invalid[2] = OsString::from("not-a-uuid");
            assert!(parse_helper_args(&invalid).unwrap().is_err());
            invalid[2] = OsString::from(id.simple().to_string());
            assert!(parse_helper_args(&invalid).unwrap().is_err());
        }

        #[test]
        fn mach_o_headers_expose_thin_and_universal_architectures() {
            let thin = [0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01];
            assert_eq!(
                parse_executable_architectures(&thin).unwrap(),
                [CURRENT_CPU_TYPE]
            );
            let mut fat = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 1];
            fat.extend_from_slice(&[0x01, 0x00, 0x00, 0x0c]);
            fat.extend_from_slice(&[0; 16]);
            assert_eq!(
                parse_executable_architectures(&fat).unwrap(),
                [CURRENT_CPU_TYPE]
            );
            assert!(parse_executable_architectures(&fat[..12]).is_err());
            assert!(parse_executable_architectures(&[0; 8]).is_err());
        }

        #[test]
        fn executable_paths_resolve_only_inside_a_macos_bundle() {
            assert_eq!(
                bundle_root_from_executable(Path::new(
                    "/Applications/Young Router.app/Contents/MacOS/YoungRouter"
                )),
                Some(PathBuf::from("/Applications/Young Router.app"))
            );
            assert!(bundle_root_from_executable(Path::new("/usr/bin/true")).is_none());
        }

        #[test]
        fn local_writable_temporary_volume_supports_atomic_bundle_swaps() {
            let root = tempfile::tempdir().unwrap();
            assert!(writable_directory(root.path()));
            assert!(volume_supports_swap_rename(root.path()));
        }

        #[test]
        fn metro_server_override_blocks_live_update_checks() {
            struct Cleanup(String);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let _ = Command::new("/usr/bin/defaults")
                        .args(["delete", &self.0])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }

            let root = tempfile::tempdir().unwrap();
            let bundle_id = format!("test.young-router.auto-update.{}", Uuid::new_v4().simple());
            let _cleanup = Cleanup(bundle_id.clone());
            let context = InstallContext {
                bundle: root.path().join("Test app.app"),
                executable: root.path().join("Test app.app/Contents/MacOS/Test"),
                version: ReleaseVersion::parse("1.9.1").unwrap(),
                build: 17,
                bundle_id: bundle_id.clone(),
            };

            assert!(update_allowed(&context));
            let written = Command::new("/usr/bin/defaults")
                .args([
                    "write",
                    &bundle_id,
                    "MetroServerURL",
                    "-string",
                    "http://127.0.0.1:8081/index.bundle?platform=macos",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(written.success());
            assert!(!update_allowed(&context));

            let removed = Command::new("/usr/bin/defaults")
                .args(["delete", &bundle_id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(removed.success());
            assert!(update_allowed(&context));
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn staged_update_validates_channel_signatures_and_rolls_back_failed_relaunch() {
            let root = tempfile::tempdir().unwrap();
            let installed = root.path().join("Installed app.app");
            let incoming = root.path().join("Young Router.app");
            let archive = root.path().join("release.zip");
            let bundle_id = "test.young-router.auto-update";
            make_bundle(&installed, "1.9.1", 17, "stable", bundle_id);
            let update = Update {
                version: ReleaseVersion::parse("1.10.0").unwrap(),
                build: 18,
                url: Url::parse("https://example.invalid/update.zip").unwrap(),
            };

            make_bundle(&incoming, "1.10.0", 18, "dev", bundle_id);
            run_tool(
                Path::new("/usr/bin/ditto"),
                &[
                    OsString::from("-c"),
                    OsString::from("-k"),
                    OsString::from("--sequesterRsrc"),
                    OsString::from("--keepParent"),
                    incoming.as_os_str().to_owned(),
                    archive.as_os_str().to_owned(),
                ],
            )
            .unwrap();
            let dev = StagedUpdate::new(&installed, Uuid::new_v4());
            assert!(dev.prepare(&archive, &update, bundle_id).is_err());
            assert!(!dev.directory.exists());

            fs::remove_dir_all(&incoming).unwrap();
            fs::remove_file(&archive).unwrap();
            make_bundle(&incoming, "1.10.0", 19, "stable", bundle_id);
            run_tool(
                Path::new("/usr/bin/ditto"),
                &[
                    OsString::from("-c"),
                    OsString::from("-k"),
                    OsString::from("--sequesterRsrc"),
                    OsString::from("--keepParent"),
                    incoming.as_os_str().to_owned(),
                    archive.as_os_str().to_owned(),
                ],
            )
            .unwrap();
            let wrong_build = StagedUpdate::new(&installed, Uuid::new_v4());
            assert!(wrong_build.prepare(&archive, &update, bundle_id).is_err());
            assert!(!wrong_build.directory.exists());

            fs::remove_dir_all(&incoming).unwrap();
            fs::remove_file(&archive).unwrap();
            make_bundle(&incoming, "1.10.0", 18, "stable", bundle_id);
            run_tool(
                Path::new("/usr/bin/ditto"),
                &[
                    OsString::from("-c"),
                    OsString::from("-k"),
                    OsString::from("--sequesterRsrc"),
                    OsString::from("--keepParent"),
                    incoming.as_os_str().to_owned(),
                    archive.as_os_str().to_owned(),
                ],
            )
            .unwrap();

            let rejected = StagedUpdate::new(&installed, Uuid::new_v4());
            rejected.prepare(&archive, &update, bundle_id).unwrap();
            let mut opened = Vec::new();
            let result = rejected.replace(|app| {
                let version = BundleInfo::read(app)?
                    .value("CFBundleShortVersionString")
                    .unwrap()
                    .to_owned();
                opened.push(version);
                if opened.len() == 1 {
                    bail!("fixture launch refused");
                }
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(opened, ["1.10.0", "1.9.1"]);
            assert!(!rejected.directory.exists());

            let accepted = StagedUpdate::new(&installed, Uuid::new_v4());
            accepted.prepare(&archive, &update, bundle_id).unwrap();
            let mut final_version = String::new();
            accepted
                .replace(|app| {
                    final_version = BundleInfo::read(app)?
                        .value("CFBundleShortVersionString")
                        .unwrap()
                        .to_owned();
                    Ok(())
                })
                .unwrap();
            assert_eq!(final_version, "1.10.0");
            assert!(!accepted.directory.exists());
            assert!(archive.exists());
        }

        #[cfg(target_os = "macos")]
        fn make_bundle(path: &Path, version: &str, build: u64, channel: &str, bundle_id: &str) {
            let macos = path.join("Contents/MacOS");
            fs::create_dir_all(&macos).unwrap();
            let executable = macos.join("Fixture");
            fs::copy("/usr/bin/true", &executable).unwrap();
            let mut permissions = fs::metadata(&executable).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&executable, permissions).unwrap();
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
                <plist version="1.0"><dict>
                <key>CFBundleIdentifier</key><string>{bundle_id}</string>
                <key>CFBundleExecutable</key><string>Fixture</string>
                <key>CFBundlePackageType</key><string>APPL</string>
                <key>CFBundleShortVersionString</key><string>{version}</string>
                <key>CFBundleVersion</key><string>{build}</string>
                <key>YoungRouterReleaseChannel</key><string>{channel}</string>
                <key>YoungRouterRouteScheme</key><string>young-router</string>
                </dict></plist>"#
            );
            fs::write(path.join("Contents/Info.plist"), plist).unwrap();
            run_tool(
                Path::new("/usr/bin/codesign"),
                &[
                    OsString::from("--force"),
                    OsString::from("--sign"),
                    OsString::from("-"),
                    path.as_os_str().to_owned(),
                ],
            )
            .unwrap();
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(unused_imports)]
pub(crate) use platform::{AutoUpdater, handle_helper_invocation};
