//! Per-user `ember` CLI installer, PATH manager, and post-update refresher.
//!
//! Installs the standalone console binary (`ember-cli.exe`) to
//! `%LOCALAPPDATA%\Ember\bin\ember.exe` and adds `%LOCALAPPDATA%\Ember\bin` to
//! the current user's `HKCU\Environment\Path` with zero administrator rights.

use std::path::{Path, PathBuf};

use serde::Serialize;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows::core::w;

use crate::paths;

const VERSION_STAMP_FILE: &str = "ember-cli.version";

#[derive(Serialize, Clone, Debug)]
pub struct CliInstallStatus {
    pub installed: bool,
    pub needs_repair: bool,
    pub binary_present: bool,
    pub in_path: bool,
    pub installed_version: Option<String>,
    pub bundled_version: String,
    pub install_path: String,
    pub bin_dir: String,
    pub source_available: bool,
    pub detail: String,
}

fn version_stamp_path(bin_dir: &Path) -> PathBuf {
    bin_dir.join(VERSION_STAMP_FILE)
}

/// Locate the bundled `ember-cli.exe` shipped alongside `Ember.exe` (or in
/// Cargo's target directory during development).
pub fn locate_source_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;

    let candidates = [
        dir.join("resources").join("ember-cli.exe"),
        dir.join("ember-cli.exe"),
        dir.parent()
            .map(|p| p.join("resources").join("ember-cli.exe"))
            .unwrap_or_default(),
    ];

    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// Compute the current installation status of the `ember` CLI.
pub fn status() -> CliInstallStatus {
    let bin_dir = paths::cli_bin_dir();
    let dest = paths::installed_cli_path();
    let source = locate_source_binary();
    let bundled_version = env!("CARGO_PKG_VERSION").to_string();

    let binary_present = dest.is_file();
    let user_path = read_user_path().unwrap_or_default();
    let in_path = path_contains_dir(&user_path, &bin_dir.to_string_lossy());
    let installed_version = read_installed_version(&bin_dir, binary_present);

    let out_of_date = binary_present
        && source
            .as_ref()
            .is_some_and(|src| files_differ(src, &dest).unwrap_or(false));
    let version_mismatch = binary_present
        && installed_version
            .as_deref()
            .is_some_and(|v| v != bundled_version);

    let installed = binary_present && in_path;
    let needs_repair = (binary_present && !in_path)
        || (!binary_present && in_path)
        || out_of_date
        || version_mismatch;

    let detail = if installed && !needs_repair {
        format!(
            "Installed (v{}). Open a new terminal to run ember.",
            installed_version.as_deref().unwrap_or(&bundled_version)
        )
    } else if !binary_present && in_path {
        "PATH entry exists, but ember.exe is missing. Click Repair to restore it.".to_string()
    } else if binary_present && !in_path {
        "ember.exe is copied, but its folder is not on your user PATH. Click Repair to fix it."
            .to_string()
    } else if out_of_date || version_mismatch {
        format!(
            "Installed CLI ({}) does not match Ember v{bundled_version}. Click Repair to refresh it.",
            installed_version
                .as_deref()
                .map(|v| format!("v{v}"))
                .unwrap_or_else(|| "outdated".to_string())
        )
    } else if source.is_none() {
        "CLI binary not found next to Ember.exe (build ember-cli first in dev mode).".to_string()
    } else {
        "Install the ember command for coding agents and scripts (per-user, no admin rights)."
            .to_string()
    };

    CliInstallStatus {
        installed,
        needs_repair,
        binary_present,
        in_path,
        installed_version,
        bundled_version,
        install_path: dest.to_string_lossy().into_owned(),
        bin_dir: bin_dir.to_string_lossy().into_owned(),
        source_available: source.is_some(),
        detail,
    }
}

/// Install or repair the `ember` CLI into `%LOCALAPPDATA%\Ember\bin\ember.exe`
/// and add `%LOCALAPPDATA%\Ember\bin` to `HKCU\Environment\Path`.
pub fn install() -> Result<CliInstallStatus, String> {
    let source = locate_source_binary().ok_or_else(|| {
        "Could not find bundled ember-cli.exe next to Ember.exe. Rebuild Ember or run `cargo build -p ember-cli`."
            .to_string()
    })?;
    let bin_dir = paths::cli_bin_dir();
    let dest = paths::installed_cli_path();

    copy_binary_atomic(&source, &dest)?;
    write_version_stamp(&bin_dir, env!("CARGO_PKG_VERSION"))?;

    let current_path = read_user_path().unwrap_or_default();
    let bin_dir_str = bin_dir.to_string_lossy();
    let (next_path, changed) = add_dir_to_path(&current_path, &bin_dir_str);
    if changed {
        write_user_path(&next_path)?;
        broadcast_environment_change();
    }

    crate::log::append(
        "CLI",
        &format!(
            "installed ember CLI v{} to {} (path_updated={})",
            env!("CARGO_PKG_VERSION"),
            dest.display(),
            changed
        ),
    );
    Ok(status())
}

/// Remove the `ember` CLI binary and its per-user PATH entry.
pub fn remove() -> Result<CliInstallStatus, String> {
    let bin_dir = paths::cli_bin_dir();
    let dest = paths::installed_cli_path();

    let current_path = read_user_path().unwrap_or_default();
    let bin_dir_str = bin_dir.to_string_lossy();
    let (next_path, changed) = remove_dir_from_path(&current_path, &bin_dir_str);
    if changed {
        write_user_path(&next_path)?;
        broadcast_environment_change();
    }

    if dest.exists() {
        std::fs::remove_file(&dest)
            .map_err(|e| format!("Could not remove {}: {e}", dest.display()))?;
    }
    let stamp = version_stamp_path(&bin_dir);
    if stamp.exists() {
        let _ = std::fs::remove_file(&stamp);
    }
    // Remove the bin directory only if it is now empty.
    let _ = std::fs::remove_dir(&bin_dir);

    crate::log::append(
        "CLI",
        &format!("removed ember CLI (path_updated={changed})"),
    );
    Ok(status())
}

/// Called once at Ember startup: if the user previously installed the `ember`
/// CLI and Ember has been updated, silently refresh `%LOCALAPPDATA%\Ember\bin\ember.exe`
/// so the CLI stays in sync with the running app.
pub fn refresh_if_installed() {
    let bin_dir = paths::cli_bin_dir();
    let dest = paths::installed_cli_path();
    if !dest.is_file() {
        return;
    }
    let Some(source) = locate_source_binary() else {
        return;
    };
    let bundled = env!("CARGO_PKG_VERSION");
    let stamp_matches = read_installed_version(&bin_dir, true).as_deref() == Some(bundled);
    let bytes_differ = files_differ(&source, &dest).unwrap_or(true);
    if !bytes_differ && stamp_matches {
        return;
    }

    match copy_binary_atomic(&source, &dest) {
        Ok(()) => {
            let _ = write_version_stamp(&bin_dir, bundled);
            crate::log::append(
                "CLI",
                &format!("refreshed installed ember CLI to v{bundled}"),
            );
        }
        Err(e) => {
            crate::log::append("CLI", &format!("failed to refresh installed ember CLI: {e}"));
        }
    }
}

fn read_installed_version(bin_dir: &Path, binary_present: bool) -> Option<String> {
    if !binary_present {
        return None;
    }
    std::fs::read_to_string(version_stamp_path(bin_dir))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn write_version_stamp(bin_dir: &Path, version: &str) -> Result<(), String> {
    let stamp = version_stamp_path(bin_dir);
    crate::settings::write_atomic(&stamp, version.as_bytes())
}

fn copy_binary_atomic(source: &Path, dest: &Path) -> Result<(), String> {
    paths::ensure_parent(dest);
    let tmp = dest.with_extension("exe.tmp-ember");
    std::fs::copy(source, &tmp).map_err(|e| {
        format!(
            "Could not copy {} to {}: {e}",
            source.display(),
            tmp.display()
        )
    })?;
    if let Err(rename_err) = std::fs::rename(&tmp, dest) {
        // On Windows, `rename` can fail if `dest` already exists and was briefly
        // locked; try removing `dest` and renaming again.
        if dest.exists() {
            let _ = std::fs::remove_file(dest);
            if std::fs::rename(&tmp, dest).is_ok() {
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "Could not replace {} (close any running `ember` commands and retry): {rename_err}",
            dest.display()
        ));
    }
    Ok(())
}

fn files_differ(a: &Path, b: &Path) -> std::io::Result<bool> {
    let ma = std::fs::metadata(a)?;
    let mb = std::fs::metadata(b)?;
    if ma.len() != mb.len() {
        return Ok(true);
    }
    Ok(std::fs::read(a)? != std::fs::read(b)?)
}

// ---------------------------------------------------------------------------
// Pure PATH string manipulation (unit-tested without touching HKCU)
// ---------------------------------------------------------------------------

fn normalize_path_entry(entry: &str) -> String {
    let trimmed = entry.trim().trim_matches('"').trim();
    let without_trailing = trimmed.trim_end_matches(['\\', '/']);
    without_trailing.to_ascii_lowercase()
}

const UNEXPANDED_CLI_BIN_DIR: &str = "%localappdata%\\ember\\bin";

fn entry_matches_target(entry: &str, needle: &str) -> bool {
    let norm = normalize_path_entry(entry);
    if norm == needle {
        return true;
    }
    // Also recognize the unexpanded `%LOCALAPPDATA%\Ember\bin` form when
    // targeting Ember's standard per-user CLI bin folder.
    needle.ends_with("\\ember\\bin") && norm == UNEXPANDED_CLI_BIN_DIR
}

/// True when `target_dir` already appears in a semicolon-delimited Windows PATH.
pub fn path_contains_dir(path_env: &str, target_dir: &str) -> bool {
    let needle = normalize_path_entry(target_dir);
    if needle.is_empty() {
        return false;
    }
    path_env
        .split(';')
        .any(|part| entry_matches_target(part, &needle))
}

/// Idempotently add `target_dir` to a semicolon-delimited Windows PATH.
/// Returns `(updated_path, changed)`.
pub fn add_dir_to_path(path_env: &str, target_dir: &str) -> (String, bool) {
    if path_contains_dir(path_env, target_dir) {
        return (path_env.to_string(), false);
    }
    let clean_target = target_dir.trim().trim_matches('"').trim_end_matches(['\\', '/']);
    let mut parts: Vec<&str> = path_env
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    parts.push(clean_target);
    (parts.join(";"), true)
}

/// Remove every case-insensitive match of `target_dir` from a Windows PATH,
/// leaving all other entries untouched. Returns `(updated_path, changed)`.
pub fn remove_dir_from_path(path_env: &str, target_dir: &str) -> (String, bool) {
    let needle = normalize_path_entry(target_dir);
    if needle.is_empty() {
        return (path_env.to_string(), false);
    }
    let mut changed = false;
    let kept: Vec<&str> = path_env
        .split(';')
        .filter(|part| {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return false;
            }
            if entry_matches_target(trimmed, &needle) {
                changed = true;
                false
            } else {
                true
            }
        })
        .collect();
    if !changed {
        return (path_env.to_string(), false);
    }
    (kept.join(";"), true)
}

// ---------------------------------------------------------------------------
// HKCU\Environment\Path Win32 registry helpers (no admin rights required)
// ---------------------------------------------------------------------------

fn read_user_path() -> Result<String, String> {
    unsafe {
        let mut key = Default::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Environment"),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return Ok(String::new());
        }

        let mut val_type = REG_VALUE_TYPE(0);
        let mut byte_len: u32 = 0;
        let query_len = RegQueryValueExW(
            key,
            w!("Path"),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        );
        if query_len.is_err() || byte_len == 0 {
            let _ = RegCloseKey(key);
            return Ok(String::new());
        }

        let mut buf: Vec<u16> = vec![0u16; (byte_len as usize).div_ceil(2)];
        let status = RegQueryValueExW(
            key,
            w!("Path"),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        );
        let _ = RegCloseKey(key);

        if status.is_err() || (val_type != REG_SZ && val_type != REG_EXPAND_SZ) {
            return Ok(String::new());
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(String::from_utf16_lossy(&buf[..end]))
    }
}

fn write_user_path(new_path: &str) -> Result<(), String> {
    unsafe {
        let mut key = Default::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Environment"),
            Some(0),
            KEY_SET_VALUE,
            &mut key,
        )
        .ok()
        .map_err(|e| format!("Could not open HKCU\\Environment: {e}"))?;

        let wide: Vec<u16> = new_path.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
        // Use REG_EXPAND_SZ so any existing `%USERPROFILE%` entries keep expanding.
        let status = RegSetValueExW(key, w!("Path"), Some(0), REG_EXPAND_SZ, Some(bytes));
        let _ = RegCloseKey(key);
        status
            .ok()
            .map_err(|e| format!("Could not update user PATH: {e}"))
    }
}

/// Notify Explorer and newly launched shells of the updated `HKCU\Environment`
/// on a detached background thread so clicking Install/Remove never stalls
/// Ember's UI thread while waiting on unrelated top-level windows.
fn broadcast_environment_change() {
    let _ = std::thread::Builder::new()
        .name("ember-env-broadcast".into())
        .spawn(|| {
            let env_wide: Vec<u16> = "Environment"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            unsafe {
                let _ = SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    WPARAM(0),
                    LPARAM(env_wide.as_ptr() as isize),
                    SMTO_ABORTIFHUNG,
                    500,
                    None,
                );
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_add_is_case_insensitive_and_idempotent() {
        let dir = r"C:\Users\alice\AppData\Local\Ember\bin";
        let (added, changed) = add_dir_to_path(r"C:\Tools;%USERPROFILE%\.cargo\bin", dir);
        assert!(changed);
        assert_eq!(
            added,
            r"C:\Tools;%USERPROFILE%\.cargo\bin;C:\Users\alice\AppData\Local\Ember\bin"
        );
        assert!(path_contains_dir(&added, dir));
        assert!(path_contains_dir(
            &added,
            r"c:\users\alice\appdata\local\ember\bin\"
        ));

        let (again, changed2) = add_dir_to_path(&added, r"C:\USERS\ALICE\AppData\Local\Ember\bin\");
        assert!(!changed2);
        assert_eq!(again, added);
    }

    #[test]
    fn path_remove_only_strips_target_entry() {
        let orig = r"C:\Tools;C:\Users\alice\AppData\Local\Ember\bin;%USERPROFILE%\.cargo\bin";
        let (removed, changed) =
            remove_dir_from_path(orig, r"c:\users\alice\appdata\local\ember\bin\");
        assert!(changed);
        assert_eq!(removed, r"C:\Tools;%USERPROFILE%\.cargo\bin");

        let (again, changed2) =
            remove_dir_from_path(&removed, r"C:\Users\alice\AppData\Local\Ember\bin");
        assert!(!changed2);
        assert_eq!(again, removed);
    }

    #[test]
    fn path_handles_empty_and_quoted_entries() {
        let (added, changed) = add_dir_to_path("", r"C:\Ember\bin");
        assert!(changed);
        assert_eq!(added, r"C:\Ember\bin");

        let (removed, changed) = remove_dir_from_path(r#""C:\Ember\bin\";C:\Other"#, r"C:\Ember\bin");
        assert!(changed);
        assert_eq!(removed, r"C:\Other");
    }

    #[test]
    fn path_matches_unexpanded_localappdata_form() {
        let expanded = r"C:\Users\alice\AppData\Local\Ember\bin";
        let existing = r"C:\Tools;%LOCALAPPDATA%\Ember\bin;%USERPROFILE%\.cargo\bin";
        assert!(path_contains_dir(existing, expanded));

        let (added, changed) = add_dir_to_path(existing, expanded);
        assert!(!changed);
        assert_eq!(added, existing);

        let (removed, changed2) = remove_dir_from_path(existing, expanded);
        assert!(changed2);
        assert_eq!(removed, r"C:\Tools;%USERPROFILE%\.cargo\bin");
    }
}
