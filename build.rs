use std::{env, path::Path, process::Command};

fn main() {
    println!("cargo::rerun-if-env-changed=YOUNG_ROUTER_UPSTREAMS_CHECKED");
    if env::var_os("YOUNG_ROUTER_UPSTREAMS_CHECKED").is_some() {
        return;
    }
    // Remote releases have no local mtime. Cargo reruns a build script when
    // its watched input is absent, including on an otherwise clean build.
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
    let status = Command::new(env::var_os("CARGO").unwrap())
        .current_dir(root)
        .args([
            "run",
            "--locked",
            "--quiet",
            "--manifest-path",
            "src/upstream/check/Cargo.toml",
            "--target-dir",
            "target/upstream-check",
        ])
        .status()
        .expect("run the Rust upstream release check");
    assert!(status.success(), "checklatestversion failed");
}
