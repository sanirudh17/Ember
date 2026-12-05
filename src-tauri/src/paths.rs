//! Canonical locations and identifiers for Ember.
//!
//! `APP_NAME` is the single source of truth for the window title, installer
//! name, autostart entry, named pipe and data folder.

use std::fs;
use std::path::{Path, PathBuf};

/// The one place the app name lives.
pub const APP_NAME: &str = "Ember";

/// Hook transport used by `ember.exe hook ...` to reach the running app.
pub const PIPE_NAME: &str = r"\\.\pipe\ember-hooks";

/// Two-way local CLI transport used by `ember` commands to manage command holds
/// and query live status without touching the one-way hook pipe.
pub const CLI_PIPE_NAME: &str = r"\\.\pipe\ember-cli";

/// `%APPDATA%\Ember` — user-visible settings live here.
pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

/// `%LOCALAPPDATA%\Ember` — machine-local runtime state lives here.
pub fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn token_path() -> PathBuf {
    config_dir().join("hook-token")
}

/// Written *before* the lid action is changed so a crash can be recovered.
pub fn session_state_path() -> PathBuf {
    data_dir().join("session-state.json")
}

/// Records the current `Ember.exe` path on startup so `ember --start-app`
/// can launch Ember hidden in the tray regardless of install location.
pub fn app_path_file() -> PathBuf {
    data_dir().join("app-path")
}

/// Per-user folder where `ember.exe` (the console CLI) is installed onto PATH.
pub fn cli_bin_dir() -> PathBuf {
    data_dir().join("bin")
}

/// Installed per-user CLI executable (`%LOCALAPPDATA%\Ember\bin\ember.exe`).
pub fn installed_cli_path() -> PathBuf {
    cli_bin_dir().join("ember.exe")
}

pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

/// Best-effort directory creation that swallows errors (callers degrade).
pub fn ensure_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
}
