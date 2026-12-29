//! Links the SQLite that Windows 10 and later supply, so the executable does not carry its own.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-link-lib=winsqlite3");
}
