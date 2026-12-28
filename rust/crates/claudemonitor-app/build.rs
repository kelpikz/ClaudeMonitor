//! Compiles the Slint settings window and embeds the Windows application manifest.

use std::path::Path;

fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/settings.slint", config)
        .expect("failed to compile ui/settings.slint");
    embed_windows_manifest();
}

/// Ask the MSVC linker to put `claudemonitor.manifest` into the executable.
fn embed_windows_manifest() {
    println!("cargo:rerun-if-changed=claudemonitor.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let crate_dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let manifest_path = Path::new(&crate_dir).join("claudemonitor.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest_path.display()
    );
}
