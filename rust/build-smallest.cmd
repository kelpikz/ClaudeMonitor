@echo off
rem Build the smallest release executable. It also compiles the Rust standard library for size,
rem which saves a further 0.35 MB compared with "cargo build --release".
rem
rem RUSTC_BOOTSTRAP lets the stable compiler use its unfinished -Z options. Rust does not
rem support this, so an update of Rust can break this script. The normal build does not use it.
rem It needs the "rust-src" component: rustup component add rust-src
setlocal
set RUSTC_BOOTSTRAP=1
call "%~dp0cargo-msvc.cmd" build --manifest-path "%~dp0Cargo.toml" --locked --release -p claudemonitor-app --target x86_64-pc-windows-msvc -Zbuild-std=std,panic_abort -Zbuild-std-features=optimize_for_size
exit /b %ERRORLEVEL%
