//! Two-way local named-pipe server for the `ember` CLI (`\\.\pipe\ember-cli`).
//!
//! Kept completely separate from the one-way agent hook pipe (`\\.\pipe\ember-hooks`)
//! so agent hooks remain fire-and-forget and sub-300 ms while CLI commands get
//! structured responses, exit-code semantics, and connection-bound holds for
//! `ember run`.
//!
//! Security: `PIPE_REJECT_REMOTE_CLIENTS` restricts connections to the local
//! machine, and every request must carry the per-install token from
//! `%APPDATA%\Ember\hook-token`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::core::PCWSTR;

use crate::agents::hookserver::{PROTOCOL_VERSION, ensure_token};
use crate::agents::registry::SessionState;
use crate::engine::{CommandHold, DecisionInput, Engine, clock, now_unix};
use crate::paths;

/// Maximum request line size (64 KiB).
pub const MAX_CLI_MESSAGE: usize = 64 * 1024;

pub const EXIT_OK: u8 = 0;
pub const EXIT_FAILURE: u8 = 1;
pub const EXIT_USAGE: u8 = 2;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CliRequestWire {
    pub v: u32,
    #[serde(default)]
    pub token: String,
    #[serde(flatten)]
    pub op: CliOp,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CliOp {
    Ping,
    Status,
    HoldStart {
        duration_secs: Option<u64>,
        label: Option<String>,
        pid: Option<u32>,
        #[serde(default)]
        keep_open: bool,
        #[serde(default)]
        keep_display: bool,
    },
    HoldExtend {
        id: Option<String>,
        add_secs: u64,
    },
    HoldEnd {
        id: Option<String>,
        #[serde(default)]
        all: bool,
    },
    Pause {
        duration_secs: Option<u64>,
    },
    Resume,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CommandHoldInfo {
    pub id: String,
    pub label: String,
    pub started_unix: u64,
    pub ends_unix: u64,
    pub remaining_secs: u64,
    pub total_secs: u64,
    pub countdown: String,
    pub pid: Option<u32>,
    pub connection_bound: bool,
    #[serde(default)]
    pub keep_display: bool,
}

impl CommandHoldInfo {
    pub fn from_hold(hold: &CommandHold, now_u: u64) -> Self {
        let remaining = hold.remaining(now_u);
        Self {
            id: hold.id.clone(),
            label: hold.label.clone(),
            started_unix: hold.started_unix,
            ends_unix: hold.ends_unix,
            remaining_secs: remaining,
            total_secs: hold.total_secs,
            countdown: clock(remaining),
            pid: hold.pid,
            connection_bound: hold.connection_bound,
            keep_display: hold.keep_display,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CliManualStatus {
    pub active: bool,
    pub mode: String,
    pub ends_unix: Option<u64>,
    pub remaining_secs: u64,
    pub countdown: String,
    pub unlimited: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CliAgentStatus {
    pub agent: String,
    pub name: String,
    pub folder: String,
    pub working_for_secs: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CliStatus {
    pub running: bool,
    pub version: String,
    pub engaged: bool,
    pub want_awake: bool,
    pub paused: bool,
    pub paused_remaining_secs: Option<u64>,
    pub watching: bool,
    pub status_word: String,
    pub reason: String,
    pub blocker: Option<String>,
    pub blocker_label: Option<String>,
    pub engaged_for_secs: u64,
    pub manual: Option<CliManualStatus>,
    pub agents_working: usize,
    pub working_agents: Vec<CliAgentStatus>,
    pub command_holds: Vec<CommandHoldInfo>,
    pub battery_percent: Option<u8>,
    pub plugged_in: bool,
    pub saver_on: bool,
    pub lid_held: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CliResponse {
    pub ok: bool,
    pub code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<CommandHoldInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ended_ids: Vec<String>,
    #[serde(default)]
    pub already_ended: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<CliStatus>,
}

impl CliResponse {
    fn ok() -> Self {
        Self {
            ok: true,
            code: EXIT_OK,
            message: None,
            hold: None,
            ended_ids: Vec::new(),
            already_ended: false,
            status: None,
        }
    }

    fn err(code: u8, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            code,
            message: Some(message.into()),
            hold: None,
            ended_ids: Vec::new(),
            already_ended: false,
            status: None,
        }
    }
}

pub type EngineAccess = Arc<dyn Fn(&mut dyn FnMut(&mut Engine)) + Send + Sync>;

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

/// Spawn the production CLI named pipe server on its own background thread.
pub fn spawn(with_engine: EngineAccess) {
    let token = match ensure_token() {
        Ok(token) => token,
        Err(e) => {
            crate::log::append("CLI", &format!("could not prepare CLI token: {e}"));
            return;
        }
    };
    spawn_on_pipe(paths::CLI_PIPE_NAME.to_string(), token, with_engine);
}

/// Hard ceiling on simultaneous CLI pipe client threads so a runaway script
/// cannot exhaust threads or memory.
const MAX_CLI_CLIENTS: usize = 64;

struct ClientSlot(Arc<AtomicUsize>);

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Spawn a CLI pipe server on a specific pipe name (used by production and tests).
pub fn spawn_on_pipe(pipe_name: String, token: String, with_engine: EngineAccess) {
    let active_clients = Arc::new(AtomicUsize::new(0));
    let _ = std::thread::Builder::new()
        .name("ember-cli-pipe".into())
        .spawn(move || {
            loop {
                if let Err(e) = serve_once(&pipe_name, &token, &with_engine, &active_clients) {
                    crate::log::append("CLI", &format!("cli pipe: {e}"));
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        });
}

fn serve_once(
    pipe_name: &str,
    token: &str,
    with_engine: &EngineAccess,
    active_clients: &Arc<AtomicUsize>,
) -> Result<(), String> {
    let wide: Vec<u16> = pipe_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            None,
        )
    };
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return Err("CreateNamedPipeW failed".into());
    }

    match unsafe { ConnectNamedPipe(handle, None) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
        Err(e) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(format!("ConnectNamedPipe failed: {e}"));
        }
    }

    let current = active_clients.fetch_add(1, Ordering::AcqRel);
    if current >= MAX_CLI_CLIENTS {
        active_clients.fetch_sub(1, Ordering::AcqRel);
        let _ = write_response(
            handle,
            &CliResponse::err(
                EXIT_FAILURE,
                "Too many concurrent CLI connections. Try again shortly.",
            ),
        );
        unsafe {
            let _ = DisconnectNamedPipe(handle);
            let _ = CloseHandle(handle);
        }
        return Ok(());
    }
    let slot = ClientSlot(Arc::clone(active_clients));

    let shared = SendHandle(handle);
    let token = token.to_string();
    let with_engine = Arc::clone(with_engine);
    let worker = std::thread::Builder::new()
        .name("ember-cli-client".into())
        .spawn(move || {
            let _slot = slot;
            handle_client(shared, &token, &with_engine);
        });
    match worker {
        Ok(_) => Ok(()),
        Err(_) => {
            unsafe {
                let _ = DisconnectNamedPipe(handle);
                let _ = CloseHandle(handle);
            }
            Err("could not start CLI client worker".into())
        }
    }
}

fn handle_client(handle: SendHandle, token: &str, with_engine: &EngineAccess) {
    let handle = handle.0;
    let mut held_connection_id: Option<String> = None;

    if let Some(line) = read_line(handle) {
        let (response, keep_open_id) = process_line(&line, token, with_engine);
        let _ = write_response(handle, &response);

        if let Some(hold_id) = keep_open_id {
            held_connection_id = Some(hold_id.clone());
            // Keep the pipe open for `ember run`. When the client finishes and
            // sends a HoldEnd frame, or closes the pipe, or dies abruptly,
            // ReadFile returns immediately and we release the hold.
            if let Some(next_line) = read_line(handle) {
                let (end_resp, _) = process_line(&next_line, token, with_engine);
                if end_resp.ok {
                    held_connection_id = None;
                }
                let _ = write_response(handle, &end_resp);
            }
        }
    }

    // Cleanup guard: if a connection-bound hold was not explicitly ended
    // before the pipe broke or closed, drop it immediately.
    if let Some(hold_id) = held_connection_id {
        let id = hold_id;
        with_engine(&mut |engine| {
            let outcome = engine.end_command_hold(Some(&id), false);
            if !outcome.ended.is_empty() {
                crate::log::append(
                    "CLI",
                    &format!("connection closed; released command hold {id}"),
                );
            }
        });
    }

    unsafe {
        let _ = FlushFileBuffers(handle);
        let _ = DisconnectNamedPipe(handle);
        let _ = CloseHandle(handle);
    }
}

fn read_line(handle: HANDLE) -> Option<String> {
    let mut data: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let mut read: u32 = 0;
        if unsafe { ReadFile(handle, Some(&mut buf), Some(&mut read), None) }.is_err() {
            break;
        }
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
        return None;
    }
    let text = String::from_utf8_lossy(&data);
    let line = text.lines().next().unwrap_or("").trim().to_string();
    if line.is_empty() { None } else { Some(line) }
}

fn write_response(handle: HANDLE, response: &CliResponse) -> Result<(), String> {
    let mut line = serde_json::to_string(response).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut written: u32 = 0;
    unsafe { WriteFile(handle, Some(line.as_bytes()), Some(&mut written), None) }
        .map_err(|e| e.to_string())?;
    let _ = unsafe { FlushFileBuffers(handle) };
    Ok(())
}

/// Pure request validator & dispatcher (tested directly and via live pipe).
pub fn process_line(
    line: &str,
    expected_token: &str,
    with_engine: &EngineAccess,
) -> (CliResponse, Option<String>) {
    let req: CliRequestWire = match serde_json::from_str(line) {
        Ok(req) => req,
        Err(e) => return (CliResponse::err(EXIT_USAGE, format!("Invalid CLI request: {e}")), None),
    };
    if req.v != PROTOCOL_VERSION {
        return (
            CliResponse::err(
                EXIT_FAILURE,
                format!("Unsupported CLI protocol version v{}.", req.v),
            ),
            None,
        );
    }
    if req.token != expected_token {
        return (
            CliResponse::err(EXIT_FAILURE, "CLI authentication token mismatch."),
            None,
        );
    }

    let mut response = CliResponse::err(EXIT_FAILURE, "Ember engine is unavailable.");
    let mut keep_open_id: Option<String> = None;

    with_engine(&mut |engine| {
        let now_u = engine.unix_override.unwrap_or_else(now_unix);
        match &req.op {
            CliOp::Ping => {
                let mut r = CliResponse::ok();
                r.message = Some(format!("pong {}", env!("CARGO_PKG_VERSION")));
                response = r;
            }
            CliOp::Status => {
                let mut r = CliResponse::ok();
                r.status = Some(build_status(engine, now_u));
                response = r;
            }
            CliOp::HoldStart {
                duration_secs,
                label,
                pid,
                keep_open,
                keep_display,
            } => {
                match engine.start_command_hold_with_display(
                    *duration_secs,
                    label.as_deref(),
                    *pid,
                    *keep_open,
                    *keep_display,
                ) {
                    Ok(hold) => {
                        if *keep_open {
                            keep_open_id = Some(hold.id.clone());
                        }
                        let mut r = CliResponse::ok();
                        r.hold = Some(CommandHoldInfo::from_hold(&hold, now_u));
                        response = r;
                    }
                    Err(e) => {
                        let code = if e.contains("Duration") {
                            EXIT_USAGE
                        } else {
                            EXIT_FAILURE
                        };
                        response = CliResponse::err(code, e);
                    }
                }
            }
            CliOp::HoldExtend { id, add_secs } => {
                match engine.extend_command_hold(id.as_deref(), *add_secs) {
                    Ok(hold) => {
                        let mut r = CliResponse::ok();
                        r.hold = Some(CommandHoldInfo::from_hold(&hold, now_u));
                        response = r;
                    }
                    Err(e) => {
                        let code = if e.contains("Duration") || e.contains("Extension duration") {
                            EXIT_USAGE
                        } else {
                            EXIT_FAILURE
                        };
                        response = CliResponse::err(code, e);
                    }
                }
            }
            CliOp::HoldEnd { id, all } => {
                let outcome = engine.end_command_hold(id.as_deref(), *all);
                let mut r = CliResponse::ok();
                r.ended_ids = outcome.ended.into_iter().map(|h| h.id).collect();
                r.already_ended = outcome.already_ended;
                response = r;
            }
            CliOp::Pause { duration_secs } => {
                match duration_secs {
                    Some(secs) if *secs == 0 => {
                        response = CliResponse::err(
                            EXIT_USAGE,
                            "Pause duration must be at least 1 second.",
                        );
                    }
                    Some(secs) if *secs > crate::engine::MAX_COMMAND_HOLD_SECS => {
                        response = CliResponse::err(
                            EXIT_USAGE,
                            format!(
                                "Pause duration exceeds maximum of {}h.",
                                crate::engine::MAX_COMMAND_HOLD_SECS / 3_600
                            ),
                        );
                    }
                    Some(secs) => {
                        engine.pause_for(*secs);
                        let mut r = CliResponse::ok();
                        r.status = Some(build_status(engine, now_u));
                        response = r;
                    }
                    None => {
                        engine.set_paused(true);
                        let mut r = CliResponse::ok();
                        r.status = Some(build_status(engine, now_u));
                        response = r;
                    }
                }
            }
            CliOp::Resume => {
                engine.set_paused(false);
                let mut r = CliResponse::ok();
                r.status = Some(build_status(engine, now_u));
                response = r;
            }
        }
    });

    (response, keep_open_id)
}

fn build_status(engine: &Engine, now_u: u64) -> CliStatus {
    let working_agents_count = engine.working_agents();
    let command_active = engine.command_holds.is_active();
    let guards = crate::engine::Guards {
        plugged_in: engine.battery.plugged_in,
        battery_percent: engine.battery.percent,
        saver_on: engine.battery.saver_on,
        lid_proof: engine.settings.lid_proof,
        lid_cap_exceeded: false,
        battery_floor: engine.settings.battery_floor_percent,
    };
    let decision = DecisionInput {
        manual_active: engine.manual.active,
        command_active,
        watching: engine.settings.watching,
        paused: engine.paused,
        agents_working: working_agents_count > 0,
        guards,
    };
    let blocker = decision.guards.blocker();
    let want_awake = decision.want_awake();
    let engaged = engine.last.engaged || (want_awake && engine.blocker_error.is_none());

    let manual = if engine.manual.active {
        let rem = engine.manual.remaining(now_u).unwrap_or(0);
        Some(CliManualStatus {
            active: true,
            mode: engine.manual.mode.label().to_lowercase(),
            ends_unix: engine.manual.ends_unix,
            remaining_secs: rem,
            countdown: clock(rem),
            unlimited: engine.manual.mode == crate::engine::ManualMode::Unlimited,
        })
    } else {
        None
    };

    let now_inst = std::time::Instant::now();
    let working_agents: Vec<CliAgentStatus> = engine
        .registry
        .all_sessions()
        .into_iter()
        .filter(|s| s.state == SessionState::Working && !s.stale && engine.is_watched(s.agent))
        .map(|s| CliAgentStatus {
            agent: s.agent.id().to_string(),
            name: s.agent.def().name.to_string(),
            folder: s.folder.clone(),
            working_for_secs: now_inst.duration_since(s.state_since).as_secs(),
        })
        .collect();

    let command_holds: Vec<CommandHoldInfo> = engine
        .command_holds
        .iter()
        .map(|h| CommandHoldInfo::from_hold(h, now_u))
        .collect();

    let reason = crate::engine::reason_line_with_commands(
        engaged,
        engine.paused,
        engine.manual.active,
        working_agents_count,
        command_holds.len(),
        engine.settings.watching,
    );

    let status_word = if engine.paused {
        "Paused"
    } else if blocker.is_some() && decision.base_want() {
        "Blocked"
    } else if engaged {
        "Awake"
    } else if engine.settings.watching {
        "Active"
    } else {
        "Idle"
    }
    .to_string();

    let paused_remaining_secs = if engine.paused {
        engine.paused_until_unix.map(|u| u.saturating_sub(now_u))
    } else {
        None
    };

    let engaged_for_secs = if engaged {
        engine
            .engaged_since_unix
            .map(|s| now_u.saturating_sub(s))
            .unwrap_or(0)
    } else {
        0
    };

    CliStatus {
        running: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
        engaged,
        want_awake,
        paused: engine.paused,
        paused_remaining_secs,
        watching: engine.settings.watching,
        status_word,
        reason,
        blocker: blocker.map(|b| match b {
            crate::engine::Guard::BatteryLow => "battery_low".to_string(),
            crate::engine::Guard::BatterySaver => "battery_saver".to_string(),
            crate::engine::Guard::LidCap => "lid_cap".to_string(),
        }),
        blocker_label: blocker.map(|b| b.label().to_string()),
        engaged_for_secs,
        manual,
        agents_working: working_agents_count,
        working_agents,
        command_holds,
        battery_percent: engine.battery.percent,
        plugged_in: engine.battery.plugged_in,
        saver_on: engine.battery.saver_on,
        lid_held: engine.lid_hold.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Pipes::WaitNamedPipeW;

    fn test_engine() -> Arc<Mutex<Engine>> {
        let mut e = Engine::new();
        e.process_detection = false;
        e.registry = crate::agents::registry::Registry::new();
        e.unix_override = Some(10_000);
        e.battery = crate::battery::BatteryStatus {
            present: false,
            percent: None,
            plugged_in: true,
            saver_on: false,
        };
        Arc::new(Mutex::new(e))
    }

    fn access(engine: &Arc<Mutex<Engine>>) -> EngineAccess {
        let e = Arc::clone(engine);
        Arc::new(move |f| {
            let mut guard = e.lock().unwrap();
            f(&mut guard);
        })
    }

    #[test]
    fn bad_token_and_bad_version_are_rejected() {
        let engine = test_engine();
        let acc = access(&engine);

        let wrong_tok = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "wrong".into(),
            op: CliOp::Ping,
        })
        .unwrap();
        let (resp, _) = process_line(&wrong_tok, "right", &acc);
        assert!(!resp.ok);
        assert_eq!(resp.code, EXIT_FAILURE);

        let wrong_v = serde_json::to_string(&CliRequestWire {
            v: 99,
            token: "right".into(),
            op: CliOp::Ping,
        })
        .unwrap();
        let (resp, _) = process_line(&wrong_v, "right", &acc);
        assert!(!resp.ok);
    }

    #[test]
    fn start_extend_status_end_round_trip_without_touching_manual_hold() {
        let engine = test_engine();
        {
            let mut e = engine.lock().unwrap();
            e.start_manual_secs(3_600);
        }
        let acc = access(&engine);

        let start_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::HoldStart {
                duration_secs: Some(600),
                label: Some("npm run build".into()),
                pid: None,
                keep_open: false,
                keep_display: false,
            },
        })
        .unwrap();
        let (resp, keep_id) = process_line(&start_req, "tok", &acc);
        assert!(resp.ok);
        assert!(keep_id.is_none());
        let hold = resp.hold.unwrap();
        assert_eq!(hold.label, "npm run build");
        assert_eq!(hold.remaining_secs, 600);

        // Extend it by 30m.
        let ext_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::HoldExtend {
                id: Some(hold.id.clone()),
                add_secs: 1_800,
            },
        })
        .unwrap();
        let (resp, _) = process_line(&ext_req, "tok", &acc);
        assert!(resp.ok);
        assert_eq!(resp.hold.unwrap().remaining_secs, 2_400);

        // Status reports both manual hold and command hold.
        let status_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::Status,
        })
        .unwrap();
        let (resp, _) = process_line(&status_req, "tok", &acc);
        let st = resp.status.unwrap();
        assert!(st.engaged);
        assert!(st.manual.is_some());
        assert_eq!(st.command_holds.len(), 1);

        // Ending the command hold leaves manual hold untouched.
        let end_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::HoldEnd {
                id: Some(hold.id.clone()),
                all: false,
            },
        })
        .unwrap();
        let (resp, _) = process_line(&end_req, "tok", &acc);
        assert!(resp.ok);
        assert!(!resp.already_ended);
        assert_eq!(resp.ended_ids, vec![hold.id.clone()]);
        assert!(engine.lock().unwrap().manual.active);

        // Ending again is still ok (not an error).
        let (resp2, _) = process_line(&end_req, "tok", &acc);
        assert!(resp2.ok);
        assert!(resp2.already_ended);
    }

    #[test]
    fn connection_bound_hold_drops_immediately_when_pipe_closes() {
        let engine = test_engine();
        let acc = access(&engine);
        let suffix = crate::agents::hookserver::random_token();
        let pipe_name = format!(r"\\.\pipe\ember-cli-test-{suffix}");
        let token = "testtoken12345678".to_string();

        spawn_on_pipe(pipe_name.clone(), token.clone(), acc);

        let wide: Vec<u16> = pipe_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // Wait briefly for the server thread to create the pipe instance.
        let mut handle = INVALID_HANDLE_VALUE;
        for _ in 0..40 {
            if unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 100) }.as_bool()
                && let Ok(h) = unsafe {
                    CreateFileW(
                        PCWSTR(wide.as_ptr()),
                        (GENERIC_READ | GENERIC_WRITE).0,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        None,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        None,
                    )
                }
            {
                handle = h;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !handle.is_invalid() && handle != INVALID_HANDLE_VALUE,
            "failed to connect to test CLI pipe"
        );

        let mut req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token,
            op: CliOp::HoldStart {
                duration_secs: Some(3_600),
                label: Some("cargo test".into()),
                pid: Some(std::process::id()),
                keep_open: true,
                keep_display: false,
            },
        })
        .unwrap();
        req.push('\n');

        let mut written: u32 = 0;
        unsafe { WriteFile(handle, Some(req.as_bytes()), Some(&mut written), None) }.unwrap();

        let resp_line = read_line(handle).expect("server must answer HoldStart");
        let resp: CliResponse = serde_json::from_str(&resp_line).unwrap();
        assert!(resp.ok);
        assert_eq!(engine.lock().unwrap().command_holds.len(), 1);

        // Simulate abrupt CLI crash by simply closing the pipe without HoldEnd.
        unsafe {
            let _ = CloseHandle(handle);
        }

        // Wait briefly for the server worker to observe EOF and drop the hold.
        let mut dropped = false;
        for _ in 0..40 {
            if engine.lock().unwrap().command_holds.is_empty() {
                dropped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(dropped, "connection-bound hold must drop when client disconnects");
    }

    #[test]
    fn agent_hooks_and_cli_holds_coexist_on_same_engine() {
        let engine = test_engine();
        {
            let mut e = engine.lock().unwrap();
            e.settings.watching = true;
        }
        let acc = access(&engine);
        let t0 = std::time::Instant::now();

        // 1. Agent hook arrives via the hook protocol decoder.
        let hook_frame = serde_json::to_string(&crate::agents::hookserver::HookWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            agent: "claude-code".into(),
            event: "working".into(),
            payload: r#"{"session_id":"cli-coexist","cwd":"C:\\work\\ember"}"#.into(),
            pid: None,
            ts: 0,
        })
        .unwrap();
        let hook_msg = crate::agents::hookserver::decode(&hook_frame, "tok")
            .unwrap()
            .unwrap();
        {
            let mut e = engine.lock().unwrap();
            e.registry.on_hook(hook_msg, t0);
            e.tick(t0);
            let out = e.tick(t0 + Duration::from_secs(1));
            assert!(out.snapshot.engaged);
        }

        // 2. CLI starts a command hold while the agent is working.
        let start_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::HoldStart {
                duration_secs: Some(1_800),
                label: Some("cargo test".into()),
                pid: None,
                keep_open: false,
                keep_display: false,
            },
        })
        .unwrap();
        let (resp, _) = process_line(&start_req, "tok", &acc);
        assert!(resp.ok);
        let hold_id = resp.hold.unwrap().id;

        // 3. CLI status sees both Claude Code and the command hold.
        let status_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::Status,
        })
        .unwrap();
        let (st_resp, _) = process_line(&status_req, "tok", &acc);
        let st = st_resp.status.unwrap();
        assert!(st.engaged);
        assert_eq!(st.agents_working, 1);
        assert_eq!(st.working_agents[0].name, "Claude Code");
        assert_eq!(st.command_holds.len(), 1);
        assert_eq!(st.command_holds[0].label, "cargo test");

        // 4. Agent finishes via hook -> PC stays awake for the command hold.
        let end_hook = serde_json::to_string(&crate::agents::hookserver::HookWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            agent: "claude-code".into(),
            event: "end".into(),
            payload: r#"{"session_id":"cli-coexist"}"#.into(),
            pid: None,
            ts: 0,
        })
        .unwrap();
        let end_msg = crate::agents::hookserver::decode(&end_hook, "tok")
            .unwrap()
            .unwrap();
        {
            let mut e = engine.lock().unwrap();
            e.registry.on_hook(end_msg, t0 + Duration::from_secs(2));
            let out = e.tick(t0 + Duration::from_secs(2));
            assert!(out.snapshot.engaged, "command hold must keep PC awake");
            assert_eq!(out.snapshot.agents_working, 0);
        }

        // 5. CLI ends the command hold -> final release drops OS hold cleanly.
        let end_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::HoldEnd {
                id: Some(hold_id),
                all: false,
            },
        })
        .unwrap();
        let (end_resp, _) = process_line(&end_req, "tok", &acc);
        assert!(end_resp.ok);
        {
            let mut e = engine.lock().unwrap();
            let out = e.tick(t0 + Duration::from_secs(3));
            assert!(!out.snapshot.engaged);
            assert!(!e.sleep_blocker().is_engaged());
        }
    }

    #[test]
    fn pause_resume_and_display_hold_work_over_cli_protocol() {
        let engine = test_engine();
        {
            let mut e = engine.lock().unwrap();
            e.settings.keep_display_on = false;
        }
        let acc = access(&engine);

        // Start a command hold with `--display`.
        let start_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::HoldStart {
                duration_secs: Some(900),
                label: Some("render video".into()),
                pid: None,
                keep_open: false,
                keep_display: true,
            },
        })
        .unwrap();
        let (resp, _) = process_line(&start_req, "tok", &acc);
        assert!(resp.ok);
        let hold = resp.hold.unwrap();
        assert!(hold.keep_display);
        assert!(engine.lock().unwrap().command_holds.any_keep_display());

        // Timed pause via CLI.
        let pause_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::Pause {
                duration_secs: Some(1_800),
            },
        })
        .unwrap();
        let (p_resp, _) = process_line(&pause_req, "tok", &acc);
        assert!(p_resp.ok);
        let pst = p_resp.status.unwrap();
        assert!(pst.paused);
        assert_eq!(pst.paused_remaining_secs, Some(1_800));

        // Resume via CLI.
        let resume_req = serde_json::to_string(&CliRequestWire {
            v: PROTOCOL_VERSION,
            token: "tok".into(),
            op: CliOp::Resume,
        })
        .unwrap();
        let (r_resp, _) = process_line(&resume_req, "tok", &acc);
        assert!(r_resp.ok);
        assert!(!r_resp.status.unwrap().paused);
    }
}
