use std::process::Command;

fn main() {
    // Cargo tracks package changes by default. The build entry points also
    // check on cache hits, before calling Cargo.
    if std::env::var_os("YOUNG_ROUTER_UPSTREAMS_CHECKED").is_none() {
        let status = Command::new("python3")
            .arg("scripts/check_upstream_versions.py")
            .status()
            .expect("run the upstream release check");
        assert!(status.success(), "checklatestversion failed");
    }
}
