#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::process::{Command, Stdio};

#[cfg(target_os = "macos")]
const LABEL: &str = "young.router.login";

pub fn available() -> bool {
    #[cfg(target_os = "macos")]
    {
        app_bundle().is_ok()
    }
    #[cfg(target_os = "windows")]
    {
        windows_launcher().is_ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

pub fn set(enabled: bool) -> Result<(), &'static str> {
    #[cfg(target_os = "macos")]
    {
        set_macos(enabled)
    }
    #[cfg(target_os = "windows")]
    {
        set_windows(enabled)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = enabled;
        Err("Launch at login is unavailable on this platform")
    }
}

/// Register the desktop app's own login item through ServiceManagement.
///
/// The original native host uses `SMAppService.mainApp`; the LaunchAgent in
/// `set` is only the browser-page fallback for a Core with no desktop process.
#[cfg(feature = "desktop")]
pub fn set_desktop(enabled: bool) -> Result<(), &'static str> {
    #[cfg(target_os = "macos")]
    {
        set_macos_native(enabled)
    }
    #[cfg(target_os = "windows")]
    {
        set_windows(enabled)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = enabled;
        Err("Launch at login is unavailable on this platform")
    }
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
#[link(name = "ServiceManagement", kind = "framework")]
unsafe extern "C" {}

#[cfg(all(target_os = "macos", feature = "desktop"))]
const SM_APP_SERVICE_NOT_REGISTERED: isize = 0;
#[cfg(all(target_os = "macos", feature = "desktop"))]
const SM_APP_SERVICE_ENABLED: isize = 1;
#[cfg(all(target_os = "macos", feature = "desktop"))]
const SM_APP_SERVICE_NOT_FOUND: isize = 3;

#[cfg(all(target_os = "macos", feature = "desktop"))]
fn native_login_item_action(enabled: bool, status: isize) -> bool {
    if enabled {
        status != SM_APP_SERVICE_ENABLED
    } else {
        status != SM_APP_SERVICE_NOT_REGISTERED && status != SM_APP_SERVICE_NOT_FOUND
    }
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
fn set_macos_native(enabled: bool) -> Result<(), &'static str> {
    app_bundle()?;
    if unsafe { libc::pthread_main_np() } != 0 {
        return set_macos_native_guarded(enabled);
    }
    let mut call = NativeLoginCall {
        enabled,
        result: Err("Launch at login could not be updated"),
    };
    unsafe {
        dispatch_sync_f(
            std::ptr::addr_of!(_dispatch_main_q).cast(),
            std::ptr::addr_of_mut!(call).cast(),
            Some(run_native_login_call),
        );
    }
    call.result
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
struct NativeLoginCall {
    enabled: bool,
    result: Result<(), &'static str>,
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
unsafe extern "C" fn run_native_login_call(context: *mut std::ffi::c_void) {
    let call = unsafe { &mut *context.cast::<NativeLoginCall>() };
    call.result = set_macos_native_guarded(call.enabled);
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
fn set_macos_native_guarded(enabled: bool) -> Result<(), &'static str> {
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
            set_macos_native_on_main(enabled)
        }))
    }));
    match caught {
        Ok(Ok(result)) => result,
        Ok(Err(_)) | Err(_) => Err("Launch at login could not be updated"),
    }
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
unsafe extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_sync_f(
        queue: *const std::ffi::c_void,
        context: *mut std::ffi::c_void,
        work: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    );
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
fn set_macos_native_on_main(enabled: bool) -> Result<(), &'static str> {
    use objc2::runtime::{AnyClass, AnyObject};

    unsafe {
        let Some(class) = AnyClass::get(c"SMAppService") else {
            return Err("Launch at login is unavailable on this macOS version");
        };
        // Swift renames the Objective-C `mainAppService` class property to `mainApp`.
        let service: *mut AnyObject = objc2::msg_send![class, mainAppService];
        if service.is_null() {
            return Err("Launch at login is unavailable");
        }
        let status: isize = objc2::msg_send![service, status];
        if !native_login_item_action(enabled, status) {
            return Ok(());
        }
        let changed: bool = if enabled {
            objc2::msg_send![
                service,
                registerAndReturnError: std::ptr::null_mut::<*mut AnyObject>()
            ]
        } else {
            objc2::msg_send![
                service,
                unregisterAndReturnError: std::ptr::null_mut::<*mut AnyObject>()
            ]
        };
        if changed {
            Ok(())
        } else if enabled {
            Err("Launch at login could not be registered")
        } else {
            Err("Launch at login could not be removed")
        }
    }
}

#[cfg(target_os = "macos")]
fn set_macos(enabled: bool) -> Result<(), &'static str> {
    let plist = launch_agent_path()?;
    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/{LABEL}");
    if !enabled {
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &service])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match std::fs::remove_file(plist) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err("Launch at login could not be removed"),
        }
    }

    let bundle = app_bundle()?;
    let output = Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", "Print :CFBundleIdentifier"])
        .arg(bundle.join("Contents/Info.plist"))
        .output()
        .map_err(|_| "Application bundle identifier could not be read")?;
    if !output.status.success() {
        return Err("Application bundle identifier could not be read");
    }
    let bundle_id = String::from_utf8(output.stdout)
        .map_err(|_| "Application bundle identifier is invalid")?
        .trim()
        .to_owned();
    if bundle_id.is_empty()
        || !bundle_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
    {
        return Err("Application bundle identifier is invalid");
    }
    let document = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>{LABEL}</string><key>ProgramArguments</key><array><string>/usr/bin/open</string><string>-b</string><string>{bundle_id}</string></array><key>RunAtLoad</key><true/><key>ProcessType</key><string>Interactive</string></dict></plist>
"#
    );
    std::fs::create_dir_all(plist.parent().ok_or("Launch agent path is invalid")?)
        .map_err(|_| "Launch at login could not be saved")?;
    std::fs::write(&plist, document).map_err(|_| "Launch at login could not be saved")?;
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("/bin/launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(())
}

#[cfg(target_os = "macos")]
fn app_bundle() -> Result<PathBuf, &'static str> {
    std::env::current_exe()
        .map_err(|_| "Installed application bundle could not be located")?
        .ancestors()
        .find(|path| {
            path.extension().is_some_and(|extension| extension == "app")
                && path.join("Contents/Info.plist").is_file()
        })
        .map(PathBuf::from)
        .ok_or("Installed application bundle could not be located")
}

#[cfg(target_os = "macos")]
fn launch_agent_path() -> Result<PathBuf, &'static str> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| {
            home.join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist"))
        })
        .ok_or("User home directory is unavailable")
}

#[cfg(target_os = "windows")]
fn set_windows(enabled: bool) -> Result<(), &'static str> {
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "YoungRouter";
    let mut command = Command::new("reg.exe");
    if enabled {
        let executable = windows_launcher()?;
        let data = format!("\"{}\" desktop", executable.display());
        command.args(["add", KEY, "/v", VALUE, "/t", "REG_SZ", "/d", &data, "/f"]);
    } else {
        command.args(["delete", KEY, "/v", VALUE, "/f"]);
    }
    let result = command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "Launch at login could not be updated")?;
    if result.success() || !enabled {
        Ok(())
    } else {
        Err("Launch at login could not be updated")
    }
}

#[cfg(target_os = "windows")]
fn windows_launcher() -> Result<PathBuf, &'static str> {
    let executable =
        std::env::current_exe().map_err(|_| "Installed application could not be located")?;
    for parent in executable.ancestors().skip(1).take(3) {
        for name in ["YoungRouter.exe", "Young Router.exe"] {
            let candidate = parent.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("Installed application could not be located")
}

#[cfg(all(test, target_os = "macos", feature = "desktop"))]
mod native_tests {
    use super::{native_login_item_action, set_desktop};
    use objc2::runtime::{AnyClass, AnyObject};
    use std::panic::AssertUnwindSafe;

    #[test]
    fn sm_app_service_status_skips_only_the_matching_terminal_state() {
        assert!(!native_login_item_action(true, 1));
        assert!(!native_login_item_action(false, 0));
        assert!(!native_login_item_action(false, 3));
        assert!(native_login_item_action(true, 0));
        assert!(native_login_item_action(true, 2));
        assert!(native_login_item_action(false, 1));
        assert!(native_login_item_action(false, 2));
    }

    #[test]
    fn desktop_registration_refuses_a_working_tree_binary() {
        assert!(set_desktop(true).is_err());
        assert!(set_desktop(false).is_err());
    }

    #[test]
    fn sm_app_service_main_app_selector_is_available() {
        let service = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
            let class = AnyClass::get(c"SMAppService").expect("SMAppService class");
            let service: *mut AnyObject = objc2::msg_send![class, mainAppService];
            !service.is_null()
        }));
        assert!(matches!(service, Ok(true)));
    }
}
