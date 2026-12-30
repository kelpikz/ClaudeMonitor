//! Compiles the Slint settings window and embeds the Windows manifest, icon, and version info.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "src/win_resource.rs"]
mod win_resource;

fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/settings.slint", config)
        .expect("failed to compile ui/settings.slint");
    embed_windows_manifest();
    embed_windows_resources();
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

/// Compile and link the Windows icon and `VS_VERSION_INFO` resources into `ClaudeMonitor.exe`.
fn embed_windows_resources() {
    println!("cargo:rerun-if-changed=src/win_resource.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }

    let crate_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    let version = std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");

    let icon_path = crate_dir.join("../../assets/ClaudeMonitor.ico");
    let icon_path = fs::canonicalize(&icon_path).unwrap_or(icon_path);
    // Strip extended-length `\\?\` prefix so rc.exe accepts the quoted path reliably.
    let icon_clean = win_resource::strip_verbatim_prefix(&icon_path);
    println!("cargo:rerun-if-changed={}", icon_clean.display());

    let meta = win_resource::VersionMetadata {
        version: &version,
        product_name: "ClaudeMonitor",
        internal_name: "ClaudeMonitor",
        original_filename: "ClaudeMonitor.exe",
        file_description: "ClaudeMonitor - Claude and Codex usage monitor",
        company_name: "ClaudeMonitor Contributors",
        legal_copyright: "Copyright (c) 2026 kelpikz (MIT License)",
    };

    let rc_script = win_resource::render_resource_script(&icon_clean, &meta)
        .expect("failed to render Windows resource script");
    let rc_path = out_dir.join("claudemonitor.rc");
    let res_path = out_dir.join("claudemonitor.res");
    fs::write(&rc_path, rc_script).expect("failed to write claudemonitor.rc");

    let rc_exe = find_rc_exe().expect("failed to locate Windows SDK rc.exe");
    let output = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/c")
        .arg("65001")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .unwrap_or_else(|err| panic!("failed to run {}: {err}", rc_exe.display()));
    assert!(
        output.status.success(),
        "rc.exe failed (status={}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

/// Return Windows SDK architecture subdirectories ordered with the build host first.
fn sdk_arch_search_order() -> &'static [&'static str] {
    match std::env::consts::ARCH {
        "aarch64" => &["arm64", "x64", "x86"],
        "x86" => &["x86"],
        _ => &["x64", "x86", "arm64"],
    }
}

/// Locate Windows SDK `rc.exe` on `PATH` or under `%ProgramFiles(x86)%\Windows Kits\10\bin`.
fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(status) = Command::new("rc.exe").arg("/?").output()
        && status.status.code().is_some()
    {
        return Some(PathBuf::from("rc.exe"));
    }

    let program_files = std::env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    let kits_bin = program_files.join(r"Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits_bin)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    versions.sort();
    versions.reverse();
    for version_dir in versions {
        for arch in sdk_arch_search_order() {
            let candidate = version_dir.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
