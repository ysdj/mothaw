use std::{env, path::Path, process::Command};

fn main() {
    // Cargo caches build-script results. A downstream build script must check
    // the live upstream releases on every build, even when the source tree
    // and the environment are unchanged and even if a build wrapper exported
    // the old preflight marker. In Docker the checker has its own earlier
    // stage; YR_BUILD_METADATA is its explicit offline fixture input.
    if env::var_os("YR_UPSTREAM_STAGE_CHECKED").is_some() {
        return;
    }
    // A missing watched path forces Cargo to run this script on every build.
    println!(
        "cargo::rerun-if-changed={}/remote-releases",
        env::var("OUT_DIR").unwrap()
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = if env!("CARGO_PKG_NAME") == "young-router-ui" {
        root.parent().unwrap()
    } else {
        root
    };
    let mut check = Command::new(env::var_os("CARGO").unwrap());
    check.current_dir(root).args([
        "run",
        "--locked",
        "--quiet",
        "--manifest-path",
        "src/upstream/check/Cargo.toml",
        "--target-dir",
        "target/upstream-check",
    ]);
    // The marker is only for Cargo scripts in independent upstream source
    // crates. Ignore any inherited preflight marker so a wrapper cannot skip
    // the network check for this build.
    check.env_remove("YR_UPSTREAM_STAGE_CHECKED");
    let status = check.status().expect("run the Rust upstream release check");
    assert!(status.success(), "checklatestversion failed");
}
