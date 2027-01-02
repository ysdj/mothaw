use std::{env, path::Path, process::Command};

fn main() {
    // Cargo caches build-script results. A downstream build script must check
    // the live upstream releases on every build, even when the source tree
    // and the environment are unchanged and even if a build wrapper exported
    // the old preflight marker. In Docker the checker has its own earlier
    // stage; YR_BUILD_METADATA is its explicit offline fixture input.
    println!("cargo::rerun-if-env-changed=YR_BUILD_METADATA");
    println!("cargo::rerun-if-changed=build.rs");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = if env!("CARGO_PKG_NAME") == "young-router-ui" {
        root.parent().unwrap()
    } else {
        root
    };
    let mut check = Command::new(env::var_os("CARGO").unwrap());
    check
        .current_dir(root)
        .args([
            "run",
            "--locked",
            "--quiet",
            "--manifest-path",
            "src/upstream/check/Cargo.toml",
            "--target-dir",
            "target/upstream-check",
        ]);
    // Running the build script itself already guarantees this build invokes
    // the checker. Forwarding this marker to the child prevents recursive
    // Cargo build scripts inside the checker and other package builds.
    check.env("YOUNG_ROUTER_UPSTREAMS_CHECKED", "1");
    if env::var_os("YR_BUILD_METADATA").is_some() {
        check.env("YR_CHECK_IN_DOCKER", "1");
    }
    let status = check.status().expect("run the Rust upstream release check");
    assert!(status.success(), "checklatestversion failed");
}
