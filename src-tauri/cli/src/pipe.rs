//! Named-pipe client and `--start-app` launcher for the `ember` CLI.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers,
    OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, DETACHED_PROCESS,
    PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::core::{PCWSTR, PWSTR};

use crate::protocol::{
    CLI_PIPE_NAME, CliOp, CliRequestWire, CliResponse, MAX_CLI_MESSAGE, PROTOCOL_VERSION,
};

#[derive(Debug)]
pub enum PipeError {
    NotRunning,
    Other(String),
}

pub struct PipeConn {
    handle: HANDLE,
}

impl Drop for PipeConn {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

impl PipeConn {
    /// Send one request frame and wait for the server's JSON response line.
    pub fn request(&self, op: CliOp, token: &str) -> Result<CliResponse, String> {
        let mut line = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: token.to_string(),
            op,
        })
        .map_err(|e| format!("Failed to serialize request: {e}"))?;
        line.push('\n');

        let mut written: u32 = 0;
        unsafe { WriteFile(self.handle, Some(line.as_bytes()), Some(&mut written), None) }
            .map_err(|e| format!("Failed to write to Ember CLI pipe: {e}"))?;
        let _ = unsafe { FlushFileBuffers(self.handle) };

        let mut data: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let mut read: u32 = 0;
            unsafe { ReadFile(self.handle, Some(&mut buf), Some(&mut read), None) }
                .map_err(|e| format!("Lost connection to Ember: {e}"))?;
            if read == 0 {
                break;
            }
            data.extend_from_slice(&buf[..read as usize]);
            if data.len() >= MAX_CLI_MESSAGE || data.contains(&b'\n') {
                data.truncate(MAX_CLI_MESSAGE);
                break;
            }
        }

        if data.is_empty() {
            return Err("Ember closed the connection without replying.".to_string());
        }
        let text = String::from_utf8_lossy(&data);
        let resp_line = text.lines().next().unwrap_or("").trim();
        serde_json::from_str(resp_line)
            .map_err(|e| format!("Invalid response from Ember: {e}"))
    }
}

pub fn token_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Ember")
        .join("hook-token")
}

pub fn app_path_file() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Ember")
        .join("app-path")
}

pub fn read_token() -> Result<String, String> {
    let path = token_path();
    let text = std::fs::read_to_string(&path).map_err(|_| {
        "Ember authentication token not found. Start Ember once first.".to_string()
    })?;
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Err("Ember authentication token is empty.".to_string());
    }
    Ok(trimmed)
}

/// Connect to the Ember CLI named pipe.
pub fn connect(pipe_name: &str, timeout: Duration) -> Result<PipeConn, PipeError> {
    let wide: Vec<u16> = pipe_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let deadline = Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PipeError::NotRunning);
        }
        let wait_ms = (remaining.as_millis() as u32).clamp(1, 200);
        if unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), wait_ms) }.as_bool() {
            match unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(handle) if !handle.is_invalid() && handle != INVALID_HANDLE_VALUE => {
                    return Ok(PipeConn { handle });
                }
                Ok(_) => return Err(PipeError::Other("Invalid pipe handle".into())),
                Err(e) => {
                    let code = unsafe { GetLastError() }.0;
                    if code == 2 {
                        return Err(PipeError::NotRunning);
                    }
                    if Instant::now() >= deadline {
                        return Err(PipeError::Other(format!("Could not open CLI pipe: {e}")));
                    }
                }
            }
        } else {
            let code = unsafe { GetLastError() }.0;
            // ERROR_FILE_NOT_FOUND (2) => Ember is not running.
            if code == 2 {
                return Err(PipeError::NotRunning);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Connect to Ember, optionally launching Ember hidden in the tray if
/// `start_app` is true and Ember is not yet running.
pub fn connect_or_start(start_app: bool) -> Result<(PipeConn, String), PipeError> {
    match connect(CLI_PIPE_NAME, Duration::from_millis(400)) {
        Ok(conn) => {
            let token = read_token().map_err(PipeError::Other)?;
            Ok((conn, token))
        }
        Err(PipeError::NotRunning) if start_app => {
            launch_ember_hidden().map_err(PipeError::Other)?;
            wait_for_ember(Duration::from_secs(6))
        }
        Err(err) => Err(err),
    }
}

fn wait_for_ember(timeout: Duration) -> Result<(PipeConn, String), PipeError> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(conn) = connect(CLI_PIPE_NAME, Duration::from_millis(150))
            && let Ok(token) = read_token()
            && let Ok(resp) = conn.request(CliOp::Ping, &token)
            && resp.ok
        {
            // Verify Ember's CLI server is ready via Ping, then open a fresh
            // connection for the caller's actual command.
            drop(conn);
            if let Ok(ready_conn) = connect(CLI_PIPE_NAME, Duration::from_millis(500)) {
                return Ok((ready_conn, token));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(PipeError::Other(
        "Started Ember in the background, but it did not become ready in time.".to_string(),
    ))
}

fn launch_ember_hidden() -> Result<(), String> {
    let exe = find_ember_exe().ok_or_else(|| {
        "Could not locate Ember.exe to start in the background. Open Ember once so it can register its path.".to_string()
    })?;

    // Launch via Win32 CreateProcessW with `bInheritHandles = false` so the
    // detached Ember app never inherits the caller's stdout/stderr pipes
    // (which would otherwise hang `$id = ember ... --start-app` in PowerShell).
    let mut cmd_line: Vec<u16> = format!("\"{}\" --background", exe.display())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd_line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .map_err(|e| format!("Failed to start {}: {e}", exe.display()))?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

fn find_ember_exe() -> Option<PathBuf> {
    // 1. Canonical path recorded by Ember on startup.
    if let Ok(raw) = std::fs::read_to_string(app_path_file()) {
        let candidate = PathBuf::from(raw.trim());
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 2. Sibling or parent of `ember-cli.exe` / `ember.exe`.
    if let Ok(me) = std::env::current_exe()
        && let Some(dir) = me.parent()
    {
        for candidate in [
            dir.join("Ember.exe"),
            dir.parent().map(|p| p.join("Ember.exe")).unwrap_or_default(),
            dir.parent()
                .and_then(|p| p.parent())
                .map(|p| p.join("Ember.exe"))
                .unwrap_or_default(),
        ] {
            if candidate.is_file() && !same_path(&candidate, &me) {
                return Some(candidate);
            }
        }
    }

    // 3. Standard NSIS currentUser install locations.
    if let Some(local) = dirs::data_local_dir() {
        for candidate in [
            local.join("Ember").join("Ember.exe"),
            local.join("Programs").join("Ember").join("Ember.exe"),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}
