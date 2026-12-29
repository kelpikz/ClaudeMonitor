//! Windows `.rc` resource script builder for embedding the application icon and `VS_VERSION_INFO`.
//!
//! Uses only `std` so both `build.rs` and unit tests can import this file directly without
//! duplicating version parsing, path normalization, or resource escaping logic.

use std::path::{Path, PathBuf};

/// Metadata written into the executable's Windows `VS_VERSION_INFO` resource block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionMetadata<'a> {
    pub version: &'a str,
    pub product_name: &'a str,
    pub internal_name: &'a str,
    pub original_filename: &'a str,
    pub file_description: &'a str,
    pub company_name: &'a str,
    pub legal_copyright: &'a str,
}

/// Parse a SemVer string (such as `"2.0.0-alpha.1"`) into the four `u16` fields Windows expects.
pub fn parse_version_quad(version: &str) -> Result<[u16; 4], String> {
    let core = version.trim().split(['-', '+']).next().unwrap_or_default();
    if core.is_empty() {
        return Err("version string is empty".to_string());
    }

    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() < 2 || parts.len() > 4 {
        return Err(format!(
            "expected 2 to 4 numeric version parts, got '{version}'"
        ));
    }

    let mut quad = [0u16; 4];
    for (idx, part) in parts.iter().enumerate() {
        quad[idx] = part
            .parse::<u16>()
            .map_err(|_| format!("invalid numeric version component '{part}' in '{version}'"))?;
    }
    Ok(quad)
}

/// Return `true` when `version` carries a SemVer pre-release tag (a `-` before any `+` build metadata).
pub fn is_prerelease_version(version: &str) -> bool {
    let without_build = version.trim().split('+').next().unwrap_or_default();
    without_build.contains('-')
}

/// Remove a Windows `\\?\` or `\\?\UNC\` verbatim path prefix so `rc.exe` accepts the path.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

/// Escape backslashes and double quotes for Windows resource compiler string literals.
fn escape_rc_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str(r"\\"),
            '"' => escaped.push_str("\"\""),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Render a Windows `.rc` script containing the primary icon resource and `VS_VERSION_INFO`.
pub fn render_resource_script(
    icon_path: &Path,
    meta: &VersionMetadata<'_>,
) -> Result<String, String> {
    let icon_str = icon_path.to_string_lossy();
    if icon_str.trim().is_empty() {
        return Err("icon path must not be empty".to_string());
    }
    let [major, minor, patch, build] = parse_version_quad(meta.version)?;
    let file_flags = if is_prerelease_version(meta.version) {
        "0x2L"
    } else {
        "0x0L"
    };

    let icon_escaped = escape_rc_string(&icon_str);
    let company = escape_rc_string(meta.company_name);
    let description = escape_rc_string(meta.file_description);
    let version = escape_rc_string(meta.version);
    let internal = escape_rc_string(meta.internal_name);
    let copyright = escape_rc_string(meta.legal_copyright);
    let original = escape_rc_string(meta.original_filename);
    let product = escape_rc_string(meta.product_name);

    Ok(format!(
        r#"1 ICON "{icon_escaped}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},{build}
PRODUCTVERSION {major},{minor},{patch},{build}
FILEFLAGSMASK 0x3fL
FILEFLAGS {file_flags}
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "{company}"
            VALUE "FileDescription", "{description}"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "{internal}"
            VALUE "LegalCopyright", "{copyright}"
            VALUE "OriginalFilename", "{original}"
            VALUE "ProductName", "{product}"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    ))
}
