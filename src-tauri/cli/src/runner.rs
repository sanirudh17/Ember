//! `ember run` child-process runner with connection-bound keep-awake hold.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::core::BOOL;

use crate::pipe::{PipeError, connect_or_start};
use crate::protocol::{CliOp, EXIT_FAILURE, MAX_COMMAND_HOLD_SECS};

static IN_CHILD_RUN: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> BOOL {
    // While a child command is running, let the child receive Ctrl+C and exit
    // cleanly so we can unwind, release the hold, and return its exit code.
    if IN_CHILD_RUN.load(Ordering::Relaxed) {
        BOOL(1)
    } else {
        BOOL(0)
    }
}

pub fn run_command(
    label: Option<String>,
    duration_secs: Option<u64>,
    keep_display: bool,
    start_app: bool,
    program: &str,
    args: &[String],
) -> i32 {
    let effective_label = label.unwrap_or_else(|| {
        let mut parts = vec![program.to_string()];
        parts.extend(args.iter().cloned());
        parts.join(" ")
    });

    // Try to establish a connection-bound hold before running the command.
    // If Ember is not running, print one short warning and still run the command.
    let active_hold = match connect_or_start(start_app) {
        Ok((conn, token)) => {
            let dur = duration_secs.unwrap_or(MAX_COMMAND_HOLD_SECS);
            match conn.request(
                CliOp::HoldStart {
                    duration_secs: Some(dur),
                    label: Some(effective_label),
                    pid: Some(std::process::id()),
                    keep_open: true,
                    keep_display,
                },
                &token,
            ) {
                Ok(resp) if resp.ok => Some((conn, token, resp.hold.map(|h| h.id))),
                Ok(resp) => {
                    let msg = resp
                        .message
                        .unwrap_or_else(|| "could not start command hold".to_string());
                    eprintln!("ember: warning: {msg}; running command without a keep-awake hold.");
                    None
                }
                Err(e) => {
                    eprintln!("ember: warning: {e}; running command without a keep-awake hold.");
                    None
                }
            }
        }
        Err(PipeError::NotRunning) => {
            eprintln!("ember: warning: Ember is not running; running command without a keep-awake hold.");
            None
        }
        Err(PipeError::Other(e)) => {
            eprintln!("ember: warning: {e}; running command without a keep-awake hold.");
            None
        }
    };

    IN_CHILD_RUN.store(true, Ordering::Relaxed);
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
    }

    let exit_code = match spawn_child(program, args) {
        Ok(mut child) => match child.wait() {
            Ok(status) => status.code().unwrap_or(EXIT_FAILURE),
            Err(e) => {
                eprintln!("ember: failed waiting for {program:?}: {e}");
                EXIT_FAILURE
            }
        },
        Err(e) => {
            eprintln!("ember: failed to run {program:?}: {e}");
            EXIT_FAILURE
        }
    };

    IN_CHILD_RUN.store(false, Ordering::Relaxed);
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), false);
    }

    // Explicitly release the hold on the open pipe before dropping the connection.
    if let Some((conn, token, Some(hold_id))) = active_hold {
        let _ = conn.request(
            CliOp::HoldEnd {
                id: Some(hold_id),
                all: false,
            },
            &token,
        );
    }

    exit_code
}

fn spawn_child(program: &str, args: &[String]) -> std::io::Result<std::process::Child> {
    let mut direct = Command::new(program);
    direct
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    match direct.spawn() {
        Ok(child) => Ok(child),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(resolved) = resolve_on_path(program) {
                Command::new(resolved)
                    .args(args)
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Resolve `.cmd` / `.bat` / `.exe` / `.com` on Windows `PATH` + `PATHEXT`
/// so commands like `ember run -- npm run build` work seamlessly.
fn resolve_on_path(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return None;
    }

    let path_var = std::env::var_os("PATH")?;
    let pathext = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let exts: Vec<String> = pathext
        .split(';')
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
        .collect();

    for dir in std::env::split_paths(&path_var) {
        let exact = dir.join(program);
        if exact.is_file() {
            return Some(exact);
        }
        for ext in &exts {
            let candidate = dir.join(format!("{program}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
