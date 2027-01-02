//! Rust implementations of behavior adapted from external projects.
//!
//! Keep every maintained upstream port in this directory so release review
//! can compare its version and behavior in one place.
pub(crate) mod dsh_vision;
#[path = "dubias/lib.rs"]
pub(crate) mod dubias;

pub(crate) fn version(name: &str) -> String {
    let versions: serde_json::Value =
        serde_json::from_str(include_str!("versions.json")).expect("upstream release versions");
    versions[name].as_str().expect("versioned port").to_owned()
}
