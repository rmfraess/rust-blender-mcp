//! Stops a release from being published without the bridge checksums.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=src/bridge.sha256");
    println!("cargo:rerun-if-changed=build.rs");
    // Only a packaged crate (`cargo publish`, or an install from crates.io)
    // carries this file; a source checkout builds its own bridge.
    if !Path::new(".cargo_vcs_info.json").exists() {
        return;
    }
    let pins = std::fs::read_to_string("src/bridge.sha256").unwrap_or_default();
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    assert!(
        pins.lines().next() == Some(format!("# {version}").as_str()),
        "src/bridge.sha256 has no checksums for {version}: run `node npm/pin-bridge.mjs {version}`"
    );
}
