//! Wire protocol shared between `ember-cli` and Ember's CLI pipe server.

use serde::{Deserialize, Serialize};

pub const CLI_PIPE_NAME: &str = r"\\.\pipe\ember-cli";
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_CLI_MESSAGE: usize = 64 * 1024;
pub const MAX_COMMAND_HOLD_SECS: u64 = 12 * 3_600;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CliRequestWire {
    pub v: u32,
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
        all: bool,
    },
    Pause {
        duration_secs: Option<u64>,
    },
    Resume,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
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

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CliManualStatus {
    pub active: bool,
    pub mode: String,
    pub ends_unix: Option<u64>,
    pub remaining_secs: u64,
    pub countdown: String,
    pub unlimited: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CliAgentStatus {
    pub agent: String,
    pub name: String,
    pub folder: String,
    pub working_for_secs: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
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
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub hold: Option<CommandHoldInfo>,
    #[serde(default)]
    pub ended_ids: Vec<String>,
    #[serde(default)]
    pub already_ended: bool,
    #[serde(default)]
    pub status: Option<CliStatus>,
}
