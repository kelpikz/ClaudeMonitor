//! End-to-end packaging tests for the built Windows executable and unit tests for
//! Windows resource generation and embedded application icon decoding.
#![cfg(windows)]

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

use claudemonitor_app::app_icon::{APP_ICON_PNG_BYTES, decode_app_icon_rgba};
use claudemonitor_app::win_resource::{
    VersionMetadata, is_prerelease_version, parse_version_quad, render_resource_script,
    strip_verbatim_prefix,
};

type RawHicon = *mut c_void;

/// `VS_FF_PRERELEASE` flag bit inside `VS_FIXEDFILEINFO.dwFileFlags`.
const VS_FF_PRERELEASE: u32 = 0x2;

#[repr(C)]
struct VsFixedFileInfo {
    dw_signature: u32,
    dw_struc_version: u32,
    dw_file_version_ms: u32,
    dw_file_version_ls: u32,
    dw_product_version_ms: u32,
    dw_product_version_ls: u32,
    dw_file_flags_mask: u32,
    dw_file_flags: u32,
    dw_file_os: u32,
    dw_file_type: u32,
    dw_file_subtype: u32,
    dw_file_date_ms: u32,
    dw_file_date_ls: u32,
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ExtractIconExW(
        lpsz_file: *const u16,
        n_icon_index: i32,
        phicon_large: *mut RawHicon,
        phicon_small: *mut RawHicon,
        n_icons: u32,
    ) -> u32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn DestroyIcon(hicon: RawHicon) -> i32;
}

#[link(name = "version")]
unsafe extern "system" {
    fn GetFileVersionInfoSizeW(lptstr_filename: *const u16, lpdw_handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(
        lptstr_filename: *const u16,
        dw_handle: u32,
        dw_len: u32,
        lp_data: *mut c_void,
    ) -> i32;
    fn VerQueryValueW(
        p_block: *const c_void,
        lp_sub_block: *const u16,
        lplp_buffer: *mut *mut c_void,
        pu_len: *mut u32,
    ) -> i32;
}

/// Convert a Rust string into a NUL-terminated UTF-16 buffer for Win32 calls.
fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read the raw `VS_VERSION_INFO` resource block into a 4-byte-aligned buffer.
fn read_version_info_block(exe_path: &Path) -> Option<Vec<u32>> {
    let wide_path = to_wide_null(&exe_path.to_string_lossy());
    let mut handle: u32 = 0;
    let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut handle) };
    if size == 0 {
        return None;
    }

    let word_len = (size as usize).div_ceil(4);
    let mut buffer = vec![0u32; word_len];
    let ok = unsafe {
        GetFileVersionInfoW(
            wide_path.as_ptr(),
            handle,
            size,
            buffer.as_mut_ptr().cast::<c_void>(),
        )
    };
    (ok != 0).then_some(buffer)
}

/// Query one US-English Unicode string field from a PE `VS_VERSION_INFO` block.
fn query_version_string(exe_path: &Path, field: &str) -> Option<String> {
    let buffer = read_version_info_block(exe_path)?;
    let sub_block = to_wide_null(&format!(r"\StringFileInfo\040904B0\{field}"));
    let mut value_ptr: *mut c_void = ptr::null_mut();
    let mut value_len: u32 = 0;
    let found = unsafe {
        VerQueryValueW(
            buffer.as_ptr().cast::<c_void>(),
            sub_block.as_ptr(),
            &mut value_ptr,
            &mut value_len,
        )
    };
    if found == 0 || value_ptr.is_null() || value_len == 0 {
        return None;
    }

    let slice = unsafe { std::slice::from_raw_parts(value_ptr.cast::<u16>(), value_len as usize) };
    let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    Some(String::from_utf16_lossy(&slice[..nul_pos]))
}

/// Query `VS_FIXEDFILEINFO.dwFileFlags` from a PE `VS_VERSION_INFO` block.
fn query_fixed_file_flags(exe_path: &Path) -> Option<u32> {
    let buffer = read_version_info_block(exe_path)?;
    let root = to_wide_null(r"\");
    let mut value_ptr: *mut c_void = ptr::null_mut();
    let mut value_len: u32 = 0;
    let found = unsafe {
        VerQueryValueW(
            buffer.as_ptr().cast::<c_void>(),
            root.as_ptr(),
            &mut value_ptr,
            &mut value_len,
        )
    };
    if found == 0 || value_ptr.is_null() || (value_len as usize) < size_of::<VsFixedFileInfo>() {
        return None;
    }
    let info = unsafe { &*value_ptr.cast::<VsFixedFileInfo>() };
    Some(info.dw_file_flags)
}

/// Parse the PE32/PE32+ import directory of `bytes` and return every imported DLL name.
fn parse_pe_imported_dlls(bytes: &[u8]) -> Result<Vec<String>, String> {
    let read_u16 = |off: usize| -> Result<u16, String> {
        let slice = bytes
            .get(off..off + 2)
            .ok_or_else(|| format!("PE truncated at u16 offset {off}"))?;
        Ok(u16::from_le_bytes([slice[0], slice[1]]))
    };
    let read_u32 = |off: usize| -> Result<u32, String> {
        let slice = bytes
            .get(off..off + 4)
            .ok_or_else(|| format!("PE truncated at u32 offset {off}"))?;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };

    if bytes.get(0..2) != Some(b"MZ") {
        return Err("missing MZ header".to_string());
    }
    let pe_off = read_u32(0x3C)? as usize;
    if bytes.get(pe_off..pe_off + 4) != Some(b"PE\0\0") {
        return Err("missing PE signature".to_string());
    }
    let coff_off = pe_off + 4;
    let num_sections = read_u16(coff_off + 2)? as usize;
    let opt_size = read_u16(coff_off + 16)? as usize;
    let opt_off = coff_off + 20;
    let magic = read_u16(opt_off)?;
    let data_dir_off = match magic {
        0x10B => opt_off + 96,  // PE32
        0x20B => opt_off + 112, // PE32+
        other => return Err(format!("unknown PE optional header magic 0x{other:x}")),
    };

    // Data directory entry 1 is the Import Table.
    let import_rva = read_u32(data_dir_off + 8)?;
    if import_rva == 0 {
        return Ok(Vec::new());
    }

    let sections_off = opt_off + opt_size;
    let mut sections = Vec::with_capacity(num_sections);
    for idx in 0..num_sections {
        let sec = sections_off + idx * 40;
        let virtual_size = read_u32(sec + 8)?;
        let virtual_addr = read_u32(sec + 12)?;
        let raw_size = read_u32(sec + 16)?;
        let raw_ptr = read_u32(sec + 20)?;
        sections.push((virtual_addr, virtual_size.max(raw_size), raw_ptr));
    }

    let rva_to_offset = |rva: u32| -> Option<usize> {
        for &(va, span, raw_ptr) in &sections {
            if rva >= va && rva < va.saturating_add(span) {
                return Some((raw_ptr + (rva - va)) as usize);
            }
        }
        None
    };

    let mut desc_off =
        rva_to_offset(import_rva).ok_or_else(|| "import directory RVA unmapped".to_string())?;
    let mut dlls = Vec::new();
    loop {
        let orig_first_thunk = read_u32(desc_off)?;
        let name_rva = read_u32(desc_off + 12)?;
        let first_thunk = read_u32(desc_off + 16)?;
        if orig_first_thunk == 0 && name_rva == 0 && first_thunk == 0 {
            break;
        }
        if let Some(name_off) = rva_to_offset(name_rva) {
            let tail = bytes
                .get(name_off..)
                .ok_or_else(|| "import DLL name offset out of range".to_string())?;
            let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
            dlls.push(String::from_utf8_lossy(&tail[..end]).into_owned());
        }
        desc_off += 20;
    }
    Ok(dlls)
}

// ---------------------------------------------------------------------------------------------
// End-to-end packaging tests against the real compiled executable
// ---------------------------------------------------------------------------------------------

#[test]
fn built_executable_is_named_claudemonitor_and_carries_manifest() {
    let exe_path = Path::new(env!("CARGO_BIN_EXE_ClaudeMonitor"));
    assert_eq!(
        exe_path.file_name().and_then(|n| n.to_str()),
        Some("ClaudeMonitor.exe"),
        "release binary must be named ClaudeMonitor.exe"
    );

    let bytes = fs::read(exe_path).expect("read built ClaudeMonitor.exe");
    let text = String::from_utf8_lossy(&bytes);
    for expected in [
        "{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}",
        "{1f676c76-80e1-4239-95bb-83d0f6d0da78}",
        "{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}",
        "PerMonitorV2</dpiAwareness>",
    ] {
        assert!(
            text.contains(expected),
            "embedded manifest missing {expected}"
        );
    }
}

#[test]
fn built_executable_has_no_vcruntime_dll_dependency() {
    let exe_path = Path::new(env!("CARGO_BIN_EXE_ClaudeMonitor"));
    let bytes = fs::read(exe_path).expect("read built ClaudeMonitor.exe");
    let dlls = parse_pe_imported_dlls(&bytes).expect("parse PE import table");
    let lower: Vec<String> = dlls.iter().map(|d| d.to_ascii_lowercase()).collect();

    assert!(
        lower.iter().any(|d| d == "kernel32.dll"),
        "expected kernel32.dll in PE imports, got: {dlls:?}"
    );
    assert!(
        lower.iter().any(|d| d == "winsqlite3.dll"),
        "expected winsqlite3.dll in PE imports, got: {dlls:?}"
    );
    let forbidden: Vec<&String> = lower
        .iter()
        .filter(|d| d.starts_with("vcruntime") || d.starts_with("msvcp"))
        .collect();
    assert!(
        forbidden.is_empty(),
        "portable executable must statically link CRT (found dynamic VC++ imports: {forbidden:?})"
    );
}

#[test]
fn built_executable_embeds_a_loadable_windows_application_icon() {
    let exe_path = Path::new(env!("CARGO_BIN_EXE_ClaudeMonitor"));
    let wide_path = to_wide_null(&exe_path.to_string_lossy());

    let mut large: RawHicon = ptr::null_mut();
    let mut small: RawHicon = ptr::null_mut();
    let extracted = unsafe { ExtractIconExW(wide_path.as_ptr(), 0, &mut large, &mut small, 1) };

    assert!(
        extracted >= 1 && !large.is_null(),
        "Windows ExtractIconExW found no embedded icon in {}",
        exe_path.display()
    );

    unsafe {
        if !large.is_null() {
            let _ = DestroyIcon(large);
        }
        if !small.is_null() {
            let _ = DestroyIcon(small);
        }
    }
}

#[test]
fn built_executable_embeds_windows_version_info_metadata() {
    let exe_path = Path::new(env!("CARGO_BIN_EXE_ClaudeMonitor"));
    let pkg_version = env!("CARGO_PKG_VERSION");

    assert_eq!(
        query_version_string(exe_path, "ProductName").as_deref(),
        Some("ClaudeMonitor")
    );
    assert_eq!(
        query_version_string(exe_path, "InternalName").as_deref(),
        Some("ClaudeMonitor")
    );
    assert_eq!(
        query_version_string(exe_path, "OriginalFilename").as_deref(),
        Some("ClaudeMonitor.exe")
    );
    assert_eq!(
        query_version_string(exe_path, "FileVersion").as_deref(),
        Some(pkg_version)
    );
    assert_eq!(
        query_version_string(exe_path, "ProductVersion").as_deref(),
        Some(pkg_version)
    );
    assert!(
        query_version_string(exe_path, "FileDescription")
            .is_some_and(|v| v.contains("ClaudeMonitor")),
        "FileDescription must mention ClaudeMonitor"
    );
    assert!(
        query_version_string(exe_path, "LegalCopyright").is_some_and(|v| !v.trim().is_empty()),
        "LegalCopyright must be populated"
    );

    let flags = query_fixed_file_flags(exe_path).expect("VS_FIXEDFILEINFO present");
    let expect_prerelease = is_prerelease_version(pkg_version);
    assert_eq!(
        (flags & VS_FF_PRERELEASE) != 0,
        expect_prerelease,
        "VS_FF_PRERELEASE flag mismatch for version {pkg_version}"
    );
}

// ---------------------------------------------------------------------------------------------
// Unit tests for Windows resource script generation
// ---------------------------------------------------------------------------------------------

#[test]
fn parse_version_quad_handles_semver_prerelease_and_rejects_invalid_strings() {
    assert_eq!(parse_version_quad("2.0.0"), Ok([2, 0, 0, 0]));
    assert_eq!(parse_version_quad("2.0.0-alpha.1"), Ok([2, 0, 0, 0]));
    assert_eq!(parse_version_quad("1.4.12+build.9"), Ok([1, 4, 12, 0]));
    assert_eq!(parse_version_quad("0.2"), Ok([0, 2, 0, 0]));
    assert_eq!(parse_version_quad("1.2.3.4"), Ok([1, 2, 3, 4]));
    assert_eq!(parse_version_quad(" 01.02.03 "), Ok([1, 2, 3, 0]));
    assert!(parse_version_quad("").is_err());
    assert!(parse_version_quad("1").is_err());
    assert!(parse_version_quad("1..2").is_err());
    assert!(parse_version_quad("1.2.3.4.5").is_err());
    assert!(parse_version_quad("abc.1.0").is_err());
    assert!(parse_version_quad("99999.0.0").is_err());
}

#[test]
fn is_prerelease_version_detects_hyphen_before_build_metadata() {
    assert!(is_prerelease_version("2.0.0-alpha.1"));
    assert!(is_prerelease_version("2.0.0-rc.1+build.5"));
    assert!(!is_prerelease_version("2.0.0"));
    assert!(!is_prerelease_version("2.0.0+build-1"));
}

#[test]
fn strip_verbatim_prefix_handles_drive_unc_and_plain_paths() {
    assert_eq!(
        strip_verbatim_prefix(Path::new(r"\\?\C:\work\ClaudeMonitor.ico")),
        PathBuf::from(r"C:\work\ClaudeMonitor.ico")
    );
    assert_eq!(
        strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\ClaudeMonitor.ico")),
        PathBuf::from(r"\\server\share\ClaudeMonitor.ico")
    );
    assert_eq!(
        strip_verbatim_prefix(Path::new(r"C:\work\ClaudeMonitor.ico")),
        PathBuf::from(r"C:\work\ClaudeMonitor.ico")
    );
}

#[test]
fn render_resource_script_escapes_paths_and_sets_prerelease_flag() {
    let meta = VersionMetadata {
        version: "2.0.0-alpha.1",
        product_name: "ClaudeMonitor",
        internal_name: "ClaudeMonitor",
        original_filename: "ClaudeMonitor.exe",
        file_description: "ClaudeMonitor - Usage Monitor",
        company_name: "ClaudeMonitor Contributors",
        legal_copyright: "Copyright (c) 2026 kelpikz (MIT License)",
    };

    let rc = render_resource_script(Path::new(r"C:\work\rust\assets\ClaudeMonitor.ico"), &meta)
        .expect("valid prerelease resource script");
    assert!(rc.contains(r#"1 ICON "C:\\work\\rust\\assets\\ClaudeMonitor.ico""#));
    assert!(rc.contains("FILEVERSION 2,0,0,0"));
    assert!(rc.contains("PRODUCTVERSION 2,0,0,0"));
    assert!(rc.contains("FILEFLAGS 0x2L"));
    assert!(rc.contains(r#"VALUE "ProductName", "ClaudeMonitor""#));
    assert!(rc.contains(r#"VALUE "OriginalFilename", "ClaudeMonitor.exe""#));
    assert!(rc.contains(r#"VALUE "FileVersion", "2.0.0-alpha.1""#));

    let stable_meta = VersionMetadata {
        version: "2.0.0",
        ..meta
    };
    let stable_rc =
        render_resource_script(Path::new("app.ico"), &stable_meta).expect("valid stable script");
    assert!(stable_rc.contains("FILEFLAGS 0x0L"));

    // Edge cases: empty icon path or invalid version fail cleanly.
    assert!(render_resource_script(Path::new(""), &meta).is_err());
    let bad_meta = VersionMetadata {
        version: "not-a-version",
        ..meta
    };
    assert!(render_resource_script(Path::new("app.ico"), &bad_meta).is_err());
}

// ---------------------------------------------------------------------------------------------
// Unit tests for embedded application icon PNG decoding
// ---------------------------------------------------------------------------------------------

#[test]
fn decode_app_icon_rgba_decodes_bundled_png_and_rejects_corrupt_bytes() {
    let icon = decode_app_icon_rgba(APP_ICON_PNG_BYTES).expect("valid bundled app_icon.png");
    assert_eq!(icon.width, 64);
    assert_eq!(icon.height, 64);
    assert_eq!(icon.pixels.len(), 64 * 64 * 4);

    // Top-left corner outside the rounded tile must be transparent.
    assert_eq!(icon.pixels[3], 0, "corner pixel should be transparent");

    // Verify the Terracotta Gauge artwork: dark charcoal tile, warm terracotta-amber arc,
    // and crisp warm-white center spark.
    let mut found_dark_tile = false;
    let mut found_terracotta_arc = false;
    let mut found_white_spark = false;
    for px in icon.pixels.as_chunks::<4>().0 {
        if px[3] < 250 {
            continue;
        }
        if px[0] < 45 && px[1] < 48 && px[2] < 55 {
            found_dark_tile = true;
        }
        if px[0] > 190 && px[1] > 95 && px[2] < 130 && px[0] > px[1] && px[1] > px[2] {
            found_terracotta_arc = true;
        }
        if px[0] > 230 && px[1] > 230 && px[2] > 225 {
            found_white_spark = true;
        }
    }
    assert!(
        found_dark_tile,
        "decoded icon must contain dark charcoal tile pixels"
    );
    assert!(
        found_terracotta_arc,
        "decoded icon must contain terracotta-amber gauge arc pixels"
    );
    assert!(
        found_white_spark,
        "decoded icon must contain warm-white center spark pixels"
    );

    // Edge cases: empty or corrupt PNG payloads return an error instead of panicking.
    assert!(decode_app_icon_rgba(&[]).is_err());
    assert!(decode_app_icon_rgba(b"not a png").is_err());
}
