//! The decision engine.
//!
//! One [`Engine`] owns the settings, the session registry, the process
//! detector, the manual session, the Windows sleep request and the lid-proof
//! hold. [`Engine::tick`] is called about twice a second; it re-evaluates
//! [`decision::want_awake`], engages or releases the OS hold, and returns a
//! [`Snapshot`] for the UI.
//!
//! Nothing in here talks to Tauri, so all of the interesting logic is testable.

pub mod command_hold;
pub mod decision;
pub mod manual;
pub mod snapshot;
pub mod until;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::agents::process::ProcessDetector;
use crate::agents::registry::{Registry, SessionState, any_working_or_in_grace};
use crate::agents::{AgentId, installers};
use crate::battery::{self, BatteryStatus, LID_CLOSED, POWER_DIRTY, POWER_REASSERT};
use crate::lid::{self, LidHold, RealPowerApi};
use crate::power::{self, SleepBlocker};
use crate::settings::{GRACE_SECS, STALE_TIMEOUT_MIN, Settings};

pub use command_hold::{
    CommandHold, CommandHolds, DEFAULT_COMMAND_HOLD_SECS, EndOutcome, MAX_COMMAND_HOLD_SECS,
};
pub use decision::{DecisionInput, Guard, Guards};
pub use manual::{Manual, ManualMode, PRESETS_MIN, clock, preset_label};
pub use snapshot::*;

/// How often the process tree is polled.
const PROCESS_POLL: Duration = Duration::from_secs(1);
/// How often the battery is re-read even without a power broadcast.
const BATTERY_POLL: Duration = Duration::from_secs(10);
/// How often install/detection state is recomputed while agents work.
pub const AGENT_INFO_POLL: Duration = Duration::from_secs(5);
/// The slower cadence used while nothing is working.
pub const AGENT_INFO_IDLE_POLL: Duration = Duration::from_secs(60);
/// Snapshots are never emitted faster than this, except when something marks
/// the engine dirty (user actions, hook events), which must not wait it out.
const EMIT_INTERVAL: Duration = Duration::from_secs(1);
/// How long a hold must last before the UI, tray, overlay dot, notifications,
/// and log show it engaged (filters sub-second process blips while feeling
/// effectively immediate).
pub const VISIBILITY_HOLD_DELAY: Duration = Duration::from_secs(1);
/// One chime per notification episode: within this window of the last chime
/// neither another engage chime nor a matching finish chime re-fires, so a
/// burst of short holds (settle events, dropped hooks, a thinking agent
/// re-engaging) stays visible but silent. Manual holds and battery releases
/// always notify.
pub const NOTIFY_EPISODE_DEBOUNCE: Duration = Duration::from_secs(60);
/// How long to wait before retrying `lid::engage` after a Win32 failure so a
/// locked power policy does not thrash four times per second.
const LID_RETRY_BACKOFF: Duration = Duration::from_secs(30);
/// Authoritative completion releases on the next engine tick. Approximate
/// process activity already has its own bounded hysteresis in the registry.
pub const RELEASE_FLOOR: Duration = Duration::ZERO;
/// Warn once about 5 minutes before a timed manual or command hold ends.
pub const PRE_END_WARN_BEFORE_SECS: u64 = 5 * 60;
/// Skip pre-end warnings for very short holds (under 10 minutes total).
pub const PRE_END_MIN_TOTAL_SECS: u64 = 10 * 60;

/// Which kind of hold just wrapped up when the last hold finishes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FinishSource {
    Agent,
    Command,
    Manual,
    Mixed,
}

/// A user-visible transition worth a notification and/or sound.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Notify {
    /// One or more coding agents started working.
    AgentStarted { label: String },
    /// Coding agent(s) finished while another hold is still keeping the PC awake.
    AgentFinished { label: String },
    /// A command hold started via the `ember` CLI.
    CommandStarted { label: String, until_text: String },
    /// A command hold ended while another hold is still keeping the PC awake.
    CommandFinished { label: String },
    /// A timed manual or command hold is about 5 minutes from ending.
    PreEndWarning { label: String, mins_left: u64 },
    /// The last hold of any kind ended — the PC can sleep again.
    AllFinished {
        source: FinishSource,
        label: Option<String>,
    },
    /// A battery guardrail released the hold.
    Battery,
}

/// Format a Unix timestamp as local `HH:MM` for command-hold notifications.
pub fn format_until_clock(ends_unix: u64) -> String {
    use chrono::{DateTime, Local};
    DateTime::from_timestamp(ends_unix as i64, 0)
        .map(|dt| dt.with_timezone(&Local).format("%H:%M").to_string())
        .unwrap_or_else(|| "soon".to_string())
}

/// Join one or more agent display names naturally: `"Claude Code"`,
/// `"Claude Code and Codex"`, `"Claude Code, Codex and 1 more"`.
pub fn format_agent_list(names: &[String]) -> String {
    match names.len() {
        0 => "Coding agent".to_string(),
        1 => names[0].clone(),
        2 => format!("{} and {}", names[0], names[1]),
        n => format!("{}, {} and {} more", names[0], names[1], n - 2),
    }
}

pub struct TickOutcome {
    pub snapshot: Snapshot,
    /// True when the caller should emit `state-changed`.
    pub emit: bool,
    /// True when window chrome (title, overlay icon) needs a push.
    pub chrome_changed: bool,
    pub notifications: Vec<Notify>,
    /// Every visible transition produces a toast; sound alone is debounced.
    pub toasts: Vec<Notify>,
}

/// The cached, slow-moving half of an agent's snapshot.
#[derive(Clone)]
struct AgentInfo {
    id: AgentId,
    detected: bool,
    detect_detail: String,
    installed: bool,
    needs_repair: bool,
    supported: bool,
    install_file: Option<String>,
    install_detail: String,
}

pub struct Engine {
    pub settings: Settings,
    pub registry: Registry,
    pub detector: ProcessDetector,
    harness: crate::agents::harness::HarnessReader,
    pub manual: Manual,
    pub command_holds: CommandHolds,
    pub paused: bool,
    pub paused_until_unix: Option<u64>,
    /// Set whenever something changed outside `tick` and the UI must be told.
    pub dirty: bool,

    blocker: SleepBlocker,
    pub lid_hold: Option<LidHold>,
    pub lid_engaged_unix: Option<u64>,
    pub lid_cap_tripped: bool,
    pub lid_error: Option<String>,
    lid_retry_after: Option<Instant>,
    pub blocker_error: Option<String>,
    /// The crash watchdog is spawned at most once per app run, the first time
    /// the lid override goes up. It outlives us and restores from the session
    /// state file if we die with the override still applied.
    lid_watchdog_spawned: bool,

    pub engaged_since_unix: Option<u64>,

    /// Test seams for the hardcoded always-on policy. Production keeps the
    /// defaults below; tests override them to exercise long-horizon behaviour.
    pub grace_secs: u64,
    pub stale_timeout_min: u64,
    pub lid_cap_hours: u32,

    /// Turned off by tests so the real process tree cannot influence results.
    pub process_detection: bool,

    /// Test seam: when set, the engine reads the wall clock from here instead of
    /// the OS. Production never sets it; it exists so the manual countdown and
    /// the 1 Hz emit budget can be exercised deterministically.
    pub unix_override: Option<u64>,
    /// Test seam: when set, `--pid` liveness checks for command holds consult
    /// this set instead of Win32 `OpenProcess`.
    pub pid_alive_override: Option<HashSet<u32>>,

    pub battery: BatteryStatus,
    battery_at: Option<Instant>,
    process_at: Option<Instant>,
    agent_info_at: Option<Instant>,
    alive: HashSet<u32>,
    pid_identities: HashMap<u32, u64>,
    live_agents: HashSet<AgentId>,

    agent_info: Vec<AgentInfo>,
    capabilities: Capabilities,

    pub last: Snapshot,
    last_emit: Option<Instant>,
    last_chrome: String,

    hold_started_at: Option<Instant>,
    user_visible_engaged: bool,
    /// When the last engage/finish/battery chime actually played. Gates the
    /// next chime for [`NOTIFY_EPISODE_DEBOUNCE`].
    last_notified_at: Option<Instant>,
    /// When the agent signal last went dark while a hold was up; feeds
    /// [`RELEASE_FLOOR`].
    agent_dark_since: Option<Instant>,
    /// Working agent display names already reported while engaged.
    visible_agents: Vec<String>,
    /// Active command holds `(id, label, ends_unix)` from the previous tick.
    prev_command_holds: Vec<(String, String, u64)>,
    /// Whether a manual hold was actively holding on the previous tick.
    prev_manual_active: bool,
}

impl Default for Engine {
    fn default() -> Self {
        Engine::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        let settings = Settings::load();
        let battery = battery::poll();
        let now = Instant::now();
        let mut engine = Engine {
            settings,
            registry: Registry::new(),
            detector: ProcessDetector::new(),
            harness: crate::agents::harness::HarnessReader::default(),
            manual: Manual::default(),
            command_holds: CommandHolds::new(),
            paused: false,
            paused_until_unix: None,
            dirty: true,
            blocker: SleepBlocker::new(),
            lid_hold: None,
            lid_engaged_unix: None,
            lid_cap_tripped: false,
            lid_error: None,
            lid_retry_after: None,
            blocker_error: None,
            lid_watchdog_spawned: false,
            engaged_since_unix: None,
            grace_secs: GRACE_SECS,
            stale_timeout_min: STALE_TIMEOUT_MIN,
            lid_cap_hours: 6,
            process_detection: true,
            unix_override: None,
            pid_alive_override: None,
            battery,
            battery_at: Some(now),
            process_at: None,
            agent_info_at: None,
            alive: HashSet::new(),
            pid_identities: HashMap::new(),
            live_agents: HashSet::new(),
            agent_info: Vec::new(),
            capabilities: Capabilities::default(),
            last: Snapshot::default(),
            last_emit: None,
            last_chrome: String::new(),
            hold_started_at: None,
            user_visible_engaged: false,
            last_notified_at: None,
            agent_dark_since: None,
            visible_agents: Vec::new(),
            prev_command_holds: Vec::new(),
            prev_manual_active: false,
        };
        engine.capabilities = engine.detect_capabilities();
        engine.refresh_agent_info();
        // Prime the registry so `alive` is populated before the first hygiene
        // pass, and so the first snapshot already shows real sessions.
        crate::agents::activity_cache::restore(&mut engine.registry, now);
        engine.poll_processes(now);
        // IPC can be called before the background loop's first 250 ms tick.
        // Publish discovery now instead of exposing Snapshot::default().
        let blocker = engine.guards(false).blocker();
        let working = engine.working_agents();
        engine.last = engine.build_snapshot(
            now,
            now_unix(),
            engine.settings.watching && working > 0 && blocker.is_none(),
            blocker,
            working,
        );
        engine
    }

    // -----------------------------------------------------------------------
    // Capabilities
    // -----------------------------------------------------------------------

    fn detect_capabilities(&self) -> Capabilities {
        let (build, os_name) = detect_windows_build();
        let lid_present = lid::lid_present();
        let modern_standby = lid::modern_standby();
        // The backdrop is always solid now, so Mica availability no longer
        // affects anything; the field is kept for the frontend's capability card.
        let mica_available = is_windows_11_or_greater(build);

        Capabilities {
            lid_present,
            modern_standby,
            mica_available,
            os_build: build,
            os_name,
            blocking: if modern_standby {
                "Windows power requests and the lid-close action (Modern Standby)".to_string()
            } else {
                "Windows power requests and the lid-close action".to_string()
            },
            power_requests: true,
            lid_proof_available: lid_present,
        }
    }
}

pub fn parse_build_number(raw: &str) -> Option<u32> {
    if let Some(start) = raw.find('(')
        && let Some(end) = raw[start..].find(')')
    {
        let inner = &raw[start + 1..start + end];
        if let Ok(b) = inner.trim().parse::<u32>() {
            return Some(b);
        }
    }
    if let Some(last) = raw.rsplit('.').next()
        && let Ok(b) = last.trim().parse::<u32>()
    {
        return Some(b);
    }
    raw.trim().parse::<u32>().ok()
}

pub fn is_windows_11_or_greater(build: u32) -> bool {
    build >= 22_000
}

#[repr(C)]
#[allow(non_snake_case)]
struct OsVersionInfoExW {
    dwOSVersionInfoSize: u32,
    dwMajorVersion: u32,
    dwMinorVersion: u32,
    dwBuildNumber: u32,
    dwPlatformId: u32,
    szCSDVersion: [u16; 128],
    wServicePackMajor: u16,
    wServicePackMinor: u16,
    wSuiteMask: u16,
    wProductType: u8,
    wReserved: u8,
}

type RtlGetVersionFn = unsafe extern "system" fn(*mut OsVersionInfoExW) -> i32;

fn rtl_get_version_build() -> Option<u32> {
    unsafe {
        use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        use windows::core::s;

        let ntdll = GetModuleHandleA(s!("ntdll.dll")).ok()?;
        let func = GetProcAddress(ntdll, s!("RtlGetVersion"))?;
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(func);

        let mut info: OsVersionInfoExW = std::mem::zeroed();
        info.dwOSVersionInfoSize = std::mem::size_of::<OsVersionInfoExW>() as u32;

        if rtl_get_version(&mut info) == 0 {
            Some(info.dwBuildNumber)
        } else {
            None
        }
    }
}

fn registry_build() -> Option<u32> {
    use windows::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::w;

    unsafe {
        let mut key = Default::default();
        let subkey = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, Some(0), KEY_READ, &mut key).is_err() {
            return None;
        }

        let val_name = w!("CurrentBuildNumber");
        let mut buf = [0u16; 64];
        let mut len = (buf.len() * 2) as u32;
        let mut val_type = REG_SZ;

        let status = RegQueryValueExW(
            key,
            val_name,
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut len),
        );
        let _ = RegCloseKey(key);

        if status.is_ok() {
            let u16_len = (len as usize) / 2;
            let end = buf[..u16_len]
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(u16_len);
            let s = String::from_utf16_lossy(&buf[..end]);
            parse_build_number(&s)
        } else {
            None
        }
    }
}

pub fn detect_windows_build() -> (u32, String) {
    let build = rtl_get_version_build().or_else(registry_build).unwrap_or(0);
    let os_name = if build >= 22_000 {
        format!("Windows 11, build {build}")
    } else if build > 0 {
        format!("Windows 10, build {build}")
    } else {
        "Windows".to_string()
    };
    (build, os_name)
}

impl Engine {
    // -----------------------------------------------------------------------
    // Agent info cache
    // -----------------------------------------------------------------------

    fn refresh_agent_info(&mut self) {
        let mut info = Vec::with_capacity(AgentId::ALL.len());
        for agent in AgentId::ALL {
            let (detected, detect_detail) = crate::agents::detect(agent);
            let st = installers::status(agent);
            info.push(AgentInfo {
                id: agent,
                detected,
                detect_detail,
                installed: st.installed,
                needs_repair: st.needs_repair,
                supported: installers::supported(agent),
                install_file: st.file,
                install_detail: st.detail,
            });
        }
        self.agent_info = info;
        self.agent_info_at = Some(Instant::now());
    }

    // -----------------------------------------------------------------------
    // Watching
    // -----------------------------------------------------------------------

    /// The single Overview master toggle now gates every agent.
    pub fn is_watched(&self, _agent: AgentId) -> bool {
        self.settings.watching
    }

    fn watch_test(&self) -> impl Fn(AgentId) -> bool + '_ {
        |agent: AgentId| self.is_watched(agent)
    }

    pub fn working_agents(&self) -> usize {
        AgentId::ALL
            .iter()
            .filter(|a| self.is_watched(**a) && self.registry.working_count(**a) > 0)
            .count()
    }

    /// Display names of every watched agent currently working, in stable order.
    fn working_agent_names(&self) -> Vec<String> {
        AgentId::ALL
            .iter()
            .filter(|a| self.is_watched(**a) && self.registry.working_count(**a) > 0)
            .map(|a| a.def().name.to_string())
            .collect()
    }

    pub fn watched_agents(&self) -> usize {
        AgentId::ALL.iter().filter(|a| self.is_watched(**a)).count()
    }

    // -----------------------------------------------------------------------
    // Manual session control
    // -----------------------------------------------------------------------

    pub fn start_manual_secs(&mut self, secs: u64) {
        self.paused = false;
        self.paused_until_unix = None;
        self.manual.start_secs(self.clock_now(), secs.max(1));
        self.lid_cap_tripped = false;
        self.dirty = true;
    }

    /// Resolve "Until HH:MM" against the local zone (DST-aware) and start.
    pub fn start_manual_until(&mut self, hour: u32, minute: u32) -> until::UntilTarget {
        let now = chrono::Local::now();
        let target = until::resolve_until(&chrono::Local, &now, hour, minute);
        let secs = target.seconds.max(1) as u64;
        self.paused = false;
        self.paused_until_unix = None;
        self.manual.start_until(self.clock_now(), secs);
        self.lid_cap_tripped = false;
        self.dirty = true;
        target
    }

    pub fn start_manual_unlimited(&mut self) {
        self.paused = false;
        self.paused_until_unix = None;
        self.manual.start_unlimited(self.clock_now());
        self.lid_cap_tripped = false;
        self.dirty = true;
    }

    pub fn stop_manual(&mut self) {
        self.manual.stop();
        self.dirty = true;
    }

    pub fn extend_manual(&mut self, secs: u64) {
        self.manual.extend(secs);
        self.dirty = true;
    }

    // -----------------------------------------------------------------------
    // Command holds (CLI / script source)
    // -----------------------------------------------------------------------

    /// Start a new independent command hold with an optional per-hold display
    /// override (`--display`). Never cancels or replaces manual or agent holds.
    pub fn start_command_hold_with_display(
        &mut self,
        duration_secs: Option<u64>,
        label: Option<&str>,
        pid: Option<u32>,
        connection_bound: bool,
        keep_display: bool,
    ) -> Result<CommandHold, String> {
        let mut hold = self.start_command_hold(duration_secs, label, pid, connection_bound)?;
        if keep_display {
            self.command_holds.set_keep_display(&hold.id, true);
            hold.keep_display = true;
        }
        Ok(hold)
    }

    /// Start a new independent command hold. Never cancels or replaces manual
    /// or agent holds.
    pub fn start_command_hold(
        &mut self,
        duration_secs: Option<u64>,
        label: Option<&str>,
        pid: Option<u32>,
        connection_bound: bool,
    ) -> Result<CommandHold, String> {
        let pid_birth = if let Some(p) = pid {
            if let Some(ref alive_set) = self.pid_alive_override {
                if !alive_set.contains(&p) {
                    return Err(format!("Process {p} is not running."));
                }
                None
            } else {
                let birth = command_hold::query_process_alive_birth(p)
                    .ok_or_else(|| format!("Process {p} is not running."))?;
                Some(birth)
            }
        } else {
            None
        };

        let now_u = self.clock_now();
        let hold = self.command_holds.start(
            now_u,
            duration_secs,
            label,
            pid,
            pid_birth,
            connection_bound,
        )?;
        self.dirty = true;
        crate::log::append(
            "CLI",
            &format!(
                "command hold started: id={} label={:?} dur={}s pid={:?} conn={}",
                hold.id, hold.label, hold.total_secs, hold.pid, hold.connection_bound
            ),
        );
        Ok(hold)
    }

    /// Extend an existing command hold.
    pub fn extend_command_hold(
        &mut self,
        id: Option<&str>,
        add_secs: u64,
    ) -> Result<CommandHold, String> {
        let now_u = self.clock_now();
        let hold = self.command_holds.extend(now_u, id, add_secs)?;
        self.dirty = true;
        crate::log::append(
            "CLI",
            &format!(
                "command hold extended: id={} label={:?} +{}s remaining={}s",
                hold.id,
                hold.label,
                add_secs,
                hold.remaining(now_u)
            ),
        );
        Ok(hold)
    }

    /// End one or all command holds. Never cancels manual or agent holds.
    pub fn end_command_hold(&mut self, id: Option<&str>, all: bool) -> EndOutcome {
        let outcome = self.command_holds.end(id, all);
        if !outcome.ended.is_empty() {
            for hold in &outcome.ended {
                crate::log::append(
                    "CLI",
                    &format!("command hold ended: id={} label={:?}", hold.id, hold.label),
                );
            }
            self.dirty = true;
        }
        outcome
    }

    /// Pause releases everything, including a running manual session.
    pub fn set_paused(&mut self, paused: bool) {
        if paused && !self.paused {
            self.manual.stop();
        }
        self.paused = paused;
        self.paused_until_unix = None;
        self.dirty = true;
    }

    /// Timed pause (e.g. 30 minutes / 1 hour). Releases everything and resumes
    /// automatically when the timer expires, or immediately on `set_paused(false)`.
    pub fn pause_for(&mut self, secs: u64) {
        self.manual.stop();
        self.paused = true;
        self.paused_until_unix = Some(self.clock_now().saturating_add(secs.max(1)));
        self.dirty = true;
    }

    pub fn clear_lid_cap(&mut self) {
        self.lid_cap_tripped = false;
        self.lid_retry_after = None;
        self.lid_error = None;
        self.dirty = true;
    }

    /// Apply updated user settings, clearing lid retry backoffs and stale lid
    /// errors whenever lid-related preferences change.
    pub fn apply_settings(&mut self, settings: Settings) {
        let lid_changed = settings.lid_proof != self.settings.lid_proof
            || settings.require_charger_for_lid != self.settings.require_charger_for_lid;
        if lid_changed {
            self.lid_retry_after = None;
            self.lid_error = None;
            if !settings.lid_proof {
                self.lid_cap_tripped = false;
            }
        }
        self.settings = settings;
        self.dirty = true;
    }

    /// Put the lid action back immediately (used by the Reliability card).
    pub fn release_lid_now(&mut self) {
        if let Some(hold) = self.lid_hold.take()
            && let Err(e) = lid::restore(&RealPowerApi, &hold)
        {
            self.lid_error = Some(e);
        }
        self.lid_engaged_unix = None;
        self.dirty = true;
    }

    // -----------------------------------------------------------------------
    // Polling
    // -----------------------------------------------------------------------

    fn poll_battery(&mut self, now: Instant) {
        let broadcast = POWER_DIRTY.swap(false, Ordering::Relaxed);
        let elapsed = self
            .battery_at
            .map(|t| now.duration_since(t) >= BATTERY_POLL)
            .unwrap_or(true);
        if broadcast || elapsed {
            self.battery = battery::poll();
            self.battery_at = Some(now);
        }
    }

    fn poll_processes(&mut self, now: Instant) {
        let agents = AgentId::ALL.to_vec();
        let (detections, alive) = self.detector.poll(&agents, now);
        self.alive = alive;
        self.pid_identities = self.detector.all_identities();
        self.live_agents = self.detector.live_agents();
        self.registry.on_process(&detections, now);
        self.harness.poll(
            &mut self.registry,
            &self.alive,
            self.detector.harness_state_roots(),
            now,
        );
        self.process_at = Some(now);
    }

    // -----------------------------------------------------------------------
    // Guards
    // -----------------------------------------------------------------------

    fn guards(&self, lid_cap_exceeded: bool) -> Guards {
        Guards {
            plugged_in: self.battery.plugged_in,
            battery_percent: self.battery.percent,
            saver_on: self.battery.saver_on,
            lid_proof: self.settings.lid_proof,
            lid_cap_exceeded,
            battery_floor: self.settings.battery_floor_percent,
        }
    }

    fn lid_capped(&self, now_unix: u64, base_want: bool, battery_blocked: bool) -> bool {
        // Nothing is holding the machine awake, so the cap cannot matter.
        if !base_want || battery_blocked || !self.settings.lid_proof {
            return false;
        }
        // While a hold is still wanted, the latch keeps the cap tripped: it is
        // cleared in `tick` once the hold is released, not here.
        if self.lid_cap_tripped {
            return true;
        }
        let Some(started) = self.lid_engaged_unix else {
            return false;
        };
        if self.lid_hold.is_none() {
            return false;
        }
        now_unix.saturating_sub(started) >= u64::from(self.lid_cap_hours) * 3_600
    }

    // -----------------------------------------------------------------------
    // Main tick
    // -----------------------------------------------------------------------

    /// The current wall-clock second, or the test override when one is set.
    fn clock_now(&self) -> u64 {
        self.unix_override.unwrap_or_else(now_unix)
    }

    pub fn tick(&mut self, now: Instant) -> TickOutcome {
        let now_u = self.clock_now();

        if self.paused
            && let Some(until) = self.paused_until_unix
            && now_u >= until
        {
            self.paused = false;
            self.paused_until_unix = None;
            self.dirty = true;
        }

        self.poll_battery(now);

        if self.process_detection
            && self
                .process_at
                .map(|t| now.duration_since(t) >= PROCESS_POLL)
                .unwrap_or(true)
        {
            self.poll_processes(now);
        }

        // Install/detection state touches the disk (PATH walks, config file
        // reads): poll fast only while something is actually working; when
        // fully idle the drift is invisible and the idle cost matters.
        let info_interval = if self.manual.active
            || self.command_holds.is_active()
            || self.registry.any_working(|_| true)
        {
            AGENT_INFO_POLL
        } else {
            AGENT_INFO_IDLE_POLL
        };
        if self
            .agent_info_at
            .map(|t| now.duration_since(t) >= info_interval)
            .unwrap_or(true)
        {
            self.refresh_agent_info();
        }

        let pruned = self.registry.tick_with_processes(
            Duration::from_secs(self.stale_timeout_min * 60),
            &self.alive,
            &self.pid_identities,
            self.process_detection.then_some(&self.live_agents),
            now,
        );
        if !pruned.is_empty() {
            for (agent, session_id, pid) in pruned {
                crate::agents::activity_cache::remove(agent, &session_id, pid);
                crate::log::append(
                    "SESSION",
                    &format!(
                        "{} pid={} pruned (process exited or vanished)",
                        agent.id(),
                        pid.map(|p| p.to_string()).unwrap_or_else(|| "none".into())
                    ),
                );
            }
            self.dirty = true;
        }

        if self.manual.expired(now_u) {
            self.manual.stop();
        }

        let pid_override = self.pid_alive_override.clone();
        let expired_commands = self.command_holds.prune(now_u, |pid, birth| {
            if let Some(ref set) = pid_override {
                set.contains(&pid)
            } else {
                command_hold::is_pid_alive(pid, birth)
            }
        });
        if !expired_commands.is_empty() {
            for hold in &expired_commands {
                crate::log::append(
                    "CLI",
                    &format!(
                        "command hold expired/pruned: id={} label={:?}",
                        hold.id, hold.label
                    ),
                );
            }
            self.dirty = true;
        }

        // --- decision -----------------------------------------------------
        let grace = Duration::from_secs(self.grace_secs);
        let agents_working = {
            let watch = self.watch_test();
            any_working_or_in_grace(&self.registry, watch, grace, &self.alive, now)
        };
        // No extra delay after an authoritative idle/end transition.
        let agent_signal = if agents_working {
            self.agent_dark_since = None;
            true
        } else if (self.hold_started_at.is_some() || self.user_visible_engaged)
            && !self.last.manual.active
            && self.last.command_holds.is_empty()
        {
            let dark_since = *self.agent_dark_since.get_or_insert(now);
            now.duration_since(dark_since) < RELEASE_FLOOR
        } else {
            self.agent_dark_since = None;
            false
        };
        let command_active = self.command_holds.is_active();
        let decision = DecisionInput {
            manual_active: self.manual.active,
            command_active,
            watching: self.settings.watching,
            paused: self.paused,
            agents_working: agent_signal,
            guards: self.guards(false),
        };
        let base_want = decision.base_want();

        let battery_blocked = decision.guards.blocker().is_some();
        let lid_cap_exceeded = self.lid_capped(now_u, base_want, battery_blocked);
        // The lid safety cap only retires the lid override (see
        // `should_release_lid`); it must never veto the keep-awake hold
        // itself, or a single long session would drop the hold while agents
        // are still working. Only battery guards stop the hold.
        let blocker = decision.guards.blocker();
        let want = decision.want_awake();

        // Lid-proof can be gated on AC power. Unplugging restores the lid
        // action while the normal keep-awake hold continues; plugging back in
        // re-engages the override on the next tick.
        let charger_ok = !self.settings.require_charger_for_lid || self.battery.plugged_in;

        if lid_cap_exceeded && !self.lid_cap_tripped {
            self.lid_cap_tripped = true;
        }
        if !base_want || battery_blocked {
            self.lid_cap_tripped = false;
        }

        // --- apply --------------------------------------------------------
        let working_agents = self.working_agents();
        // Remember when the hold ended so the DISENGAGE line can report how
        // long it lasted (the release branch used to clear it first, making
        // every line say `held_for=0s`).
        let mut released_since_unix: Option<u64> = None;

        if want {
            // Fix for the reported lid bug: a hold that is still wanted must
            // still release a stale lid override the moment lid-proof is turned
            // off (or the lid vanishes, or the cap trips). Previously the
            // `if want` branch could only ever *engage* the lid hold, so the
            // "Do nothing" lid action lingered until the whole hold ended.
            if should_release_lid(
                self.settings.lid_proof,
                self.capabilities.lid_present,
                lid_cap_exceeded,
                self.lid_hold.is_some(),
                charger_ok,
            ) {
                self.release_lid_now();
            }

            if self.engaged_since_unix.is_none() {
                self.engaged_since_unix = Some(now_u);
            }
            if self.hold_started_at.is_none() {
                self.hold_started_at = Some(now);
            }
            let reason = power::reason_string_with_commands(
                self.manual.active,
                working_agents,
                self.command_holds.len(),
            );
            // Manual holds always keep the display awake so Windows Modern Standby
            // (S0 Low Power Idle) cannot black out the screen and transition to
            // standby after VIDEOIDLE expires during unattended tasks like renders.
            // Automatic agent holds follow the user's `keep_display_on` preference
            // while holding SystemRequired + ExecutionRequired.
            let keep_display = self.settings.keep_display_on
                || self.manual.active
                || self.command_holds.any_keep_display();
            let reassert = POWER_REASSERT.swap(false, Ordering::Relaxed);
            let result = if reassert && self.blocker.is_engaged() {
                self.blocker.reassert(&reason, keep_display)
            } else {
                self.blocker.engage(&reason, keep_display)
            };
            match result {
                Ok(()) => self.blocker_error = None,
                Err(e) => self.blocker_error = Some(e),
            }

            if self.settings.lid_proof
                && self.capabilities.lid_present
                && !lid_cap_exceeded
                && charger_ok
                && self.lid_hold.is_none()
                && self.lid_retry_after.is_none_or(|t| now >= t)
            {
                match lid::engage(&RealPowerApi) {
                    Ok(hold) => {
                        self.lid_hold = Some(hold);
                        self.lid_engaged_unix = Some(now_u);
                        self.lid_error = None;
                        self.lid_retry_after = None;
                        // One watchdog per app run: it blocks on our PID and
                        // restores from the session state file if we die while
                        // the override is up. Normal exits delete that file
                        // first, so the watchdog no-ops.
                        if !self.lid_watchdog_spawned {
                            self.lid_watchdog_spawned = crate::watchdog::spawn_detached(
                                &crate::paths::session_state_path(),
                            );
                            crate::log::append(
                                "LID",
                                if self.lid_watchdog_spawned {
                                    "lid watchdog spawned"
                                } else {
                                    "lid watchdog failed to spawn"
                                },
                            );
                        }
                    }
                    Err(e) => {
                        self.lid_error = Some(e);
                        // Back off before retrying so a locked power policy never
                        // thrashes the Win32 power API four times a second.
                        self.lid_engaged_unix = None;
                        self.lid_retry_after = Some(now + LID_RETRY_BACKOFF);
                    }
                }
            }
        } else {
            self.blocker.release();
            released_since_unix = self.engaged_since_unix.take();
            self.lid_retry_after = None;
            if self.lid_hold.is_some() {
                self.release_lid_now();
            }
        }

        // --- transitions --------------------------------------------------
        let is_user_visible = if want {
            if self.manual.active || self.command_holds.is_active() {
                true
            } else if let Some(started) = self.hold_started_at {
                now.duration_since(started) >= VISIBILITY_HOLD_DELAY
            } else {
                false
            }
        } else {
            false
        };

        let mut notifications = Vec::new();
        let mut toasts = Vec::new();
        // One chime per episode: within NOTIFY_EPISODE_DEBOUNCE of the last
        // chime neither another agent engage nor a matching agent finish
        // re-fires sound, so a burst of short agent holds stays visible but
        // quiet. Command holds, pre-end warnings, and battery releases always
        // notify.
        let episode_open = self
            .last_notified_at
            .map(|t| now.duration_since(t) < NOTIFY_EPISODE_DEBOUNCE)
            .unwrap_or(false);

        let unblocked = !self.paused && blocker.is_none();
        let current_working_agents = if self.settings.watching && unblocked {
            self.working_agent_names()
        } else {
            Vec::new()
        };
        let current_cmd_holds: Vec<(String, String, u64)> = if unblocked {
            self.command_holds
                .iter()
                .map(|h| (h.id.clone(), h.label.clone(), h.ends_unix))
                .collect()
        } else {
            Vec::new()
        };

        let started_cmds: Vec<(String, String, u64)> = current_cmd_holds
            .iter()
            .filter(|(id, _, _)| !self.prev_command_holds.iter().any(|(pid, _, _)| pid == id))
            .cloned()
            .collect();
        let ended_cmds: Vec<(String, String, u64)> = self
            .prev_command_holds
            .iter()
            .filter(|(id, _, _)| !current_cmd_holds.iter().any(|(cid, _, _)| cid == id))
            .cloned()
            .collect();
        let manual_active_unblocked = self.manual.active && unblocked;
        let manual_ended = self.prev_manual_active && !manual_active_unblocked;

        if is_user_visible {
            let was_engaged = self.user_visible_engaged;
            if !was_engaged {
                self.user_visible_engaged = true;
                let reason = power::reason_string_with_commands(
                    self.manual.active,
                    working_agents,
                    self.command_holds.len(),
                );
                let mut matched_pids: Vec<String> = self
                    .registry
                    .all_sessions()
                    .iter()
                    .filter(|s| s.state == SessionState::Working && !s.stale)
                    .map(|s| format!("{}:{:?}(folder={})", s.agent.id(), s.pid, s.folder))
                    .collect();
                if matched_pids.is_empty() && !self.manual.active && self.command_holds.is_empty() {
                    matched_pids = self
                        .registry
                        .in_grace(|_| true, grace, &self.alive, now)
                        .iter()
                        .map(|s| format!("{}:{:?}(folder={},grace)", s.agent.id(), s.pid, s.folder))
                        .collect();
                }
                crate::log::append(
                    "DECISION",
                    &format!(
                        "ENGAGE: reason='{reason}', matched=[{}]",
                        matched_pids.join(", ")
                    ),
                );
            }

            let started_agents: Vec<String> = current_working_agents
                .iter()
                .filter(|name| !self.visible_agents.contains(name))
                .cloned()
                .collect();
            let ended_agents: Vec<String> = self
                .visible_agents
                .iter()
                .filter(|name| !current_working_agents.contains(name))
                .cloned()
                .collect();

            if !started_agents.is_empty() {
                let evt = Notify::AgentStarted {
                    label: format_agent_list(&started_agents),
                };
                toasts.push(evt.clone());
                if !episode_open {
                    notifications.push(evt);
                    self.last_notified_at = Some(now);
                }
            }

            for (_, label, ends_unix) in &started_cmds {
                let evt = Notify::CommandStarted {
                    label: label.clone(),
                    until_text: format_until_clock(*ends_unix),
                };
                toasts.push(evt.clone());
                notifications.push(evt);
                self.last_notified_at = Some(now);
            }

            if was_engaged {
                if !ended_agents.is_empty() {
                    let evt = Notify::AgentFinished {
                        label: format_agent_list(&ended_agents),
                    };
                    toasts.push(evt.clone());
                    if !episode_open {
                        notifications.push(evt);
                        self.last_notified_at = Some(now);
                    }
                }
                for (_, label, _) in &ended_cmds {
                    let evt = Notify::CommandFinished {
                        label: label.clone(),
                    };
                    toasts.push(evt.clone());
                    notifications.push(evt);
                    self.last_notified_at = Some(now);
                }
            }

            // Pre-end warning (~5 minutes before a timed manual or command hold
            // ends). Skipped for very short holds (<10m total) and reset on extend.
            if self.manual.active
                && self.manual.ends_unix.is_some()
                && self.manual.total_secs >= PRE_END_MIN_TOTAL_SECS
                && !self.manual.pre_end_warned
            {
                let rem = self.manual.remaining(now_u).unwrap_or(0);
                if rem > 0 && rem <= PRE_END_WARN_BEFORE_SECS {
                    self.manual.pre_end_warned = true;
                    let evt = Notify::PreEndWarning {
                        label: "Manual hold".to_string(),
                        mins_left: rem.div_ceil(60).max(1),
                    };
                    toasts.push(evt.clone());
                    notifications.push(evt);
                }
            }
            for hold in self.command_holds.iter_mut() {
                if hold.total_secs >= PRE_END_MIN_TOTAL_SECS && !hold.pre_end_warned {
                    let rem = hold.remaining(now_u);
                    if rem > 0 && rem <= PRE_END_WARN_BEFORE_SECS {
                        hold.pre_end_warned = true;
                        let evt = Notify::PreEndWarning {
                            label: hold.label.clone(),
                            mins_left: rem.div_ceil(60).max(1),
                        };
                        toasts.push(evt.clone());
                        notifications.push(evt);
                    }
                }
            }

            self.visible_agents = current_working_agents;
        } else if self.user_visible_engaged {
            self.user_visible_engaged = false;
            let held_secs = released_since_unix
                .map(|since| now_u.saturating_sub(since))
                .unwrap_or(0);

            if blocker.is_some() {
                self.visible_agents.clear();
                if !self.paused {
                    toasts.push(Notify::Battery);
                    notifications.push(Notify::Battery);
                    self.last_notified_at = Some(now);
                }
            } else if !self.paused {
                // Coalesce into one clear final notification instead of a flood
                // of per-source finish toasts.
                let ended_agents = std::mem::take(&mut self.visible_agents);
                let has_agent = !ended_agents.is_empty();
                let has_cmd = !ended_cmds.is_empty();
                let has_manual = manual_ended;
                let source_count = usize::from(has_agent) + usize::from(has_cmd) + usize::from(has_manual);
                let (source, label) = if source_count > 1 {
                    (FinishSource::Mixed, None)
                } else if has_cmd {
                    let lbl = if ended_cmds.len() == 1 {
                        Some(ended_cmds[0].1.clone())
                    } else {
                        None
                    };
                    (FinishSource::Command, lbl)
                } else if has_agent {
                    (FinishSource::Agent, Some(format_agent_list(&ended_agents)))
                } else if has_manual {
                    (FinishSource::Manual, None)
                } else {
                    (FinishSource::Agent, None)
                };

                let evt = Notify::AllFinished { source, label };
                toasts.push(evt.clone());
                if source != FinishSource::Agent || !episode_open {
                    notifications.push(evt);
                    self.last_notified_at = Some(now);
                }
            } else {
                self.visible_agents.clear();
            }
            self.visible_agents.clear();
            crate::log::append("DECISION", &format!("DISENGAGE: held_for={}s", held_secs));
            self.hold_started_at = None;
        } else {
            self.visible_agents.clear();
            if !want && self.hold_started_at.is_some() {
                let held_ms = self
                    .hold_started_at
                    .map(|t| now.duration_since(t).as_millis())
                    .unwrap_or(0);
                crate::log::append(
                    "DECISION",
                    &format!("DISENGAGE_EARLY (silent, <1s): held_for={}ms", held_ms),
                );
                self.hold_started_at = None;
            }
        }

        self.prev_command_holds = current_cmd_holds;
        self.prev_manual_active = manual_active_unblocked;
        // --- snapshot -----------------------------------------------------
        let snapshot = self.build_snapshot(now, now_u, want, blocker, working_agents);
        let emit = self.should_emit(now, &snapshot);
        let chrome_changed = self.push_chrome(&snapshot);

        self.last = snapshot.clone();
        TickOutcome {
            snapshot,
            emit,
            chrome_changed,
            notifications,
            toasts,
        }
    }

    // -----------------------------------------------------------------------
    // Snapshot construction
    // -----------------------------------------------------------------------

    fn build_snapshot(
        &self,
        now: Instant,
        now_u: u64,
        want: bool,
        blocker: Option<Guard>,
        working_agents: usize,
    ) -> Snapshot {
        // `engaged` mirrors the actual OS request, not just intent: if the
        // power request failed, the UI must not claim the PC is held awake.
        let engaged = self.user_visible_engaged && self.blocker.is_engaged();
        let engaged_for_secs = if engaged {
            self.engaged_since_unix
                .map(|since| now_u.saturating_sub(since))
                .unwrap_or(0)
        } else {
            0
        };
        let paused_remaining_secs = if self.paused {
            self.paused_until_unix
                .map(|until| until.saturating_sub(now_u))
        } else {
            None
        };
        let paused_countdown = paused_remaining_secs.map(clock);

        let title = snapshot::taskbar_title(engaged, self.paused, working_agents);
        let reason = snapshot::reason_line_with_commands(
            engaged,
            self.paused,
            self.manual.active,
            working_agents,
            self.command_holds.len(),
            self.settings.watching,
        );
        let command_holds: Vec<CommandHoldSnapshot> = self
            .command_holds
            .iter()
            .map(|h| {
                let remaining = h.remaining(now_u);
                CommandHoldSnapshot {
                    id: h.id.clone(),
                    label: h.label.clone(),
                    started_unix: h.started_unix,
                    ends_unix: h.ends_unix,
                    remaining_secs: remaining,
                    total_secs: h.total_secs,
                    countdown: clock(remaining),
                    pid: h.pid,
                    connection_bound: h.connection_bound,
                }
            })
            .collect();

        let mut snapshot = Snapshot {
            unix_ms: now_u.saturating_mul(1_000),
            engaged,
            engaged_for_secs,
            want_awake: want,
            paused: self.paused,
            paused_remaining_secs,
            paused_countdown,
            watching: self.settings.watching,
            agents_working: working_agents,
            watched_agents: self.watched_agents(),
            blocker,
            blocker_label: blocker.map(|b| b.label().to_string()),
            blocker_detail: blocker.map(|b| b.detail(self.settings.battery_floor_percent)),
            reason,
            status_word: if self.paused {
                "Paused".to_string()
            } else if engaged {
                "Awake".to_string()
            } else if self.settings.watching {
                "Active".to_string()
            } else {
                "Idle".to_string()
            },
            title,
            command_holds,
            battery: BatterySnapshot {
                present: self.battery.present,
                percent: self.battery.percent,
                plugged_in: self.battery.plugged_in,
                saver_on: self.battery.saver_on,
                rule: blocker.map(|b| b.label().to_string()),
                percent_label: match self.battery.percent {
                    Some(p) if self.battery.present => format!("{p}%"),
                    _ if self.battery.plugged_in => "AC power".to_string(),
                    _ => "Unknown".to_string(),
                },
            },
            lid: self.lid_snapshot(now_u),
            display: self.display_snapshot(),
            capabilities: self.capabilities.clone(),
            sessions: self.session_snapshots(now),
            agents: self.agent_snapshots(),
            settings: self.settings.clone(),
            ..Snapshot::default()
        };
        snapshot.set_manual_from(&self.manual, now_u);
        snapshot
    }

    fn lid_snapshot(&self, now_u: u64) -> LidSnapshot {
        let held = self.lid_hold.is_some();
        let held_secs = self
            .lid_engaged_unix
            .map(|s| now_u.saturating_sub(s))
            .unwrap_or(0);
        let cap_secs = u64::from(self.lid_cap_hours) * 3_600;
        let note = if !self.capabilities.lid_present {
            "This machine reports no lid switch. Lid-proof is unavailable here.".to_string()
        } else if let Some(err) = self.lid_error.as_deref() {
            format!("Lid-proof failed: {err}")
        } else if self.lid_cap_tripped {
            Guard::LidCap.detail(self.settings.battery_floor_percent)
        } else if held {
            format!(
                "Lid close is temporarily set to \"Do nothing\" and will be restored automatically ({} left).",
                clock(cap_secs.saturating_sub(held_secs))
            )
        } else if self.settings.lid_proof {
            "Armed: the next hold also changes the lid-close action.".to_string()
        } else {
            "Off: closing the lid follows your Windows power plan.".to_string()
        };
        LidSnapshot {
            present: self.capabilities.lid_present,
            proof_enabled: self.settings.lid_proof,
            held,
            modern_standby: self.capabilities.modern_standby,
            cap_hours: self.lid_cap_hours,
            held_secs,
            cap_remaining_secs: if held {
                cap_secs.saturating_sub(held_secs)
            } else {
                cap_secs
            },
            closed: match LID_CLOSED.load(Ordering::Relaxed) {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            },
            note,
        }
    }

    /// Display power stays awake during any manual hold or whenever
    /// `keep_display_on` is enabled. Otherwise the display follows Windows
    /// while system and execution requests keep the PC awake.
    fn display_snapshot(&self) -> DisplaySnapshot {
        let keep = self.settings.keep_display_on || self.manual.active;
        DisplaySnapshot {
            policy_label: if keep {
                "The screen stays on".to_string()
            } else {
                "Windows manages the display".to_string()
            },
            display_kept_on: self.blocker.is_engaged() && self.blocker.keeps_display(),
            turned_off: false,
            note: if self.settings.keep_display_on {
                "Ember keeps the display awake while holding the PC.".to_string()
            } else if self.manual.active {
                "Manual hold keeps the display awake.".to_string()
            } else {
                "Windows may turn the screen off while Ember keeps the PC awake.".to_string()
            },
        }
    }

    fn session_snapshots(&self, now: Instant) -> Vec<SessionSnapshot> {
        self.registry
            .all_sessions()
            .into_iter()
            .map(|s| {
                let def = s.agent.def();
                SessionSnapshot {
                    agent: s.agent.id().to_string(),
                    agent_name: def.name.to_string(),
                    monogram: def.monogram.to_string(),
                    hue: def.hue,
                    session_id: s.session_id.clone(),
                    folder: s.folder.clone(),
                    state: s.state,
                    working_for_secs: now.duration_since(s.state_since).as_secs(),
                    last_event_unix: s.last_event_unix,
                    approximate: s.approximate,
                    stale: s.stale,
                    pid: s.pid,
                }
            })
            .collect()
    }

    fn agent_snapshots(&self) -> Vec<AgentSnapshot> {
        self.agent_info
            .iter()
            .map(|info| {
                let def = info.id.def();
                let sessions = self.registry.sessions_for(info.id);
                let last_event_unix = sessions.iter().map(|s| s.last_event_unix).max();
                AgentSnapshot {
                    id: info.id.id().to_string(),
                    name: def.name.to_string(),
                    monogram: def.monogram.to_string(),
                    hue: def.hue,
                    detected: info.detected,
                    detect_detail: info.detect_detail.clone(),
                    installed: info.installed,
                    needs_repair: info.needs_repair,
                    supported: info.supported,
                    install_file: info.install_file.clone(),
                    install_detail: info.install_detail.clone(),
                    mode: def.primary_mode(),
                    note: def.integration_note().to_string(),
                    watching: self.is_watched(info.id),
                    working: self.registry.working_count(info.id),
                    sessions: sessions.len(),
                    last_event_unix,
                }
            })
            .collect()
    }

    fn should_emit(&mut self, now: Instant, snapshot: &Snapshot) -> bool {
        let too_soon = self
            .last_emit
            .map(|t| now.duration_since(t) < EMIT_INTERVAL)
            .unwrap_or(false);
        if too_soon && !self.dirty {
            return false;
        }
        let changed = self.dirty || snapshot.signature() != self.last.signature();
        if !changed {
            return false;
        }
        self.last_emit = Some(now);
        self.dirty = false;
        true
    }

    /// Returns true when the window title changed.
    fn push_chrome(&mut self, snapshot: &Snapshot) -> bool {
        let title = snapshot.window_title();
        if title == self.last_chrome {
            return false;
        }
        self.last_chrome = title;
        true
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// The most recent snapshot, without running a tick.
    pub fn current_snapshot(&self) -> Snapshot {
        self.last.clone()
    }

    /// Force the slow-moving agent/install information to be recomputed.
    pub fn force_agent_refresh(&mut self) {
        self.refresh_agent_info();
        self.dirty = true;
    }

    pub fn sleep_blocker(&self) -> &SleepBlocker {
        &self.blocker
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Pure decision for whether a currently-held lid override has to be released
/// even while Ember keeps holding the PC awake.
///
/// The lid override is only warranted while lid-proof is on, the machine has a
/// lid, the safety cap has not tripped, and (when required) the charger is
/// connected. The moment any of those stops being true the override must go —
/// that is the bug where turning lid-proof off mid-hold left the Windows lid
/// action on "Do nothing".
///
/// Kept free of the real power API so it can be unit-tested without touching
/// the machine's power scheme.
pub fn should_release_lid(
    lid_proof: bool,
    lid_present: bool,
    cap_exceeded: bool,
    has_hold: bool,
    charger_ok: bool,
) -> bool {
    has_hold && (!lid_proof || !lid_present || cap_exceeded || !charger_ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::registry::{HookEvent, HookMessage};

    fn engine() -> Engine {
        let mut e = Engine::new();
        // Never let the real machine influence a test: default settings, no
        // process detection, no leftover sessions, and agent info pre-filled.
        e.settings = Settings::default();
        e.process_detection = false;
        e.registry = Registry::new();
        e.alive.clear();
        e.pid_identities.clear();
        e.live_agents.clear();
        e.process_at = Some(Instant::now());
        e.agent_info = AgentId::ALL
            .iter()
            .map(|a| AgentInfo {
                id: *a,
                detected: true,
                detect_detail: "test".into(),
                installed: false,
                needs_repair: false,
                supported: installers::supported(*a),
                install_file: None,
                install_detail: "test".into(),
            })
            .collect();
        e.agent_info_at = Some(Instant::now());
        // Start every test from a neutral power picture; tests that care about
        // a guard switch it on explicitly.
        e.battery = BatteryStatus {
            present: false,
            percent: None,
            plugged_in: true,
            saver_on: false,
        };
        e.battery_at = Some(Instant::now());
        POWER_DIRTY.store(false, Ordering::Relaxed);
        e
    }

    /// Freeze the battery reading so `tick` does not re-read the real machine.
    fn freeze_battery(e: &mut Engine, now: Instant) {
        e.battery_at = Some(now);
        POWER_DIRTY.store(false, Ordering::Relaxed);
    }

    #[test]
    fn first_snapshot_already_contains_discovery_and_real_settings() {
        let e = Engine::new();
        let snapshot = e.current_snapshot();
        assert_eq!(snapshot.agents.len(), AgentId::ALL.len());
        assert_eq!(snapshot.sessions.len(), e.registry.len());
        assert_eq!(snapshot.settings.watching, e.settings.watching);
        assert!(snapshot.unix_ms > 0);
    }

    #[test]
    fn every_agent_lifecycle_engages_and_releases_the_power_request() {
        for agent in AgentId::ALL {
            let mut e = engine();
            e.settings.watching = true;
            e.settings.lid_proof = false;
            let now = Instant::now();
            let message = |event| HookMessage {
                agent,
                event,
                session_id: Some("contract".into()),
                cwd: None,
                pid: None,
                ts: 0,
            };
            e.registry.on_hook(message(HookEvent::Start), now);
            assert!(!e.tick(now).snapshot.engaged);
            assert!(!e.sleep_blocker().is_engaged());
            e.registry.on_hook(message(HookEvent::Working), now);
            e.tick(now);
            assert!(e.sleep_blocker().is_engaged(), "{}", agent.id());
            assert!(e.tick(now + Duration::from_secs(1)).snapshot.engaged);
            e.registry
                .on_hook(message(HookEvent::Idle), now + Duration::from_secs(2));
            let stopped = e.tick(now + Duration::from_secs(2));
            assert!(!stopped.snapshot.engaged, "{}", agent.id());
            assert!(!e.sleep_blocker().is_engaged());
            assert!(matches!(
                stopped.toasts.as_slice(),
                [Notify::AllFinished {
                    source: FinishSource::Agent,
                    ..
                }]
            ));
        }
    }

    #[test]
    fn a_clean_engine_starts_idle_and_does_not_hold_the_pc_awake() {
        let mut e = engine();
        e.settings.watching = false;
        let out = e.tick(Instant::now());
        assert!(!out.snapshot.engaged);
        assert!(!out.snapshot.want_awake);
        assert_eq!(out.snapshot.status_word, "Idle");
        assert_eq!(out.snapshot.title, "Ember·Idle");
    }

    #[test]
    fn a_hook_makes_the_engine_engage_and_emit_engaged() {
        let mut e = engine();
        e.settings.watching = true;
        let now = Instant::now();
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("s1".into()),
                cwd: Some("C:\\work\\proj".into()),
                pid: None,
                ts: 0,
            },
            now,
        );
        // Under 1 second, visibility gate holds back user-visible state and notifications
        let out0 = e.tick(now);
        assert!(out0.notifications.is_empty());
        assert!(!out0.snapshot.engaged);

        // At 1 second of sustained activity, visibility gate and AgentStarted trigger together
        let out = e.tick(now + Duration::from_secs(1));
        assert_eq!(
            out.notifications,
            vec![Notify::AgentStarted {
                label: "Claude Code".into()
            }]
        );
        assert!(out.snapshot.engaged);
        assert_eq!(out.snapshot.agents_working, 1);
        assert_eq!(out.snapshot.title, "Ember·Awake·1 agent working");
        assert!(out.snapshot.sessions.iter().any(|s| s.folder == "proj"));

        // Going idle inside the grace window keeps the hold...
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Idle,
                session_id: Some("s1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_secs(5),
        );
        e.grace_secs = 15;
        let out = e.tick(now + Duration::from_secs(10));
        assert!(
            !out.notifications
                .iter()
                .any(|n| matches!(n, Notify::AllFinished { .. } | Notify::AgentFinished { .. }))
        );

        // ...and the release after the grace window (plus the floor) is
        // silent: the episode chimed once at +1s, so its finish chime is
        // suppressed inside the episode window — only the state drops.
        let out = e.tick(now + Duration::from_secs(30));
        assert!(
            !out.notifications
                .iter()
                .any(|n| matches!(n, Notify::AllFinished { .. }))
        );
        let out = e.tick(now + Duration::from_secs(34));
        assert!(!out.snapshot.engaged, "grace + floor lapsed: released");
        assert!(
            out.notifications.is_empty(),
            "short episode stays silent end to end"
        );
    }

    #[test]
    fn long_hold_past_the_episode_window_finishes_with_a_chime() {
        let mut e = engine();
        e.settings.watching = true;
        let now = Instant::now();
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("s1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now,
        );
        e.tick(now);
        let out = e.tick(now + Duration::from_secs(1));
        assert_eq!(
            out.notifications,
            vec![Notify::AgentStarted {
                label: "Claude Code".into()
            }]
        );

        // The turn keeps running well past the episode window (a live,
        // working session never releases), then ends at +120s.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::End,
                session_id: Some("s1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_secs(120),
        );
        // Explicit completion releases on the next engine tick.
        let out = e.tick(now + Duration::from_secs(120));
        assert!(!out.snapshot.engaged);
        assert!(
            out.notifications.iter().any(|n| matches!(
                n,
                Notify::AllFinished {
                    source: FinishSource::Agent,
                    ..
                }
            )),
            "a long hold past the episode window chimes when it finishes"
        );
    }

    #[test]
    fn pausing_stops_a_manual_session_and_releases_everything() {
        let mut e = engine();
        let now = Instant::now();
        e.start_manual_unlimited();
        let out = e.tick(now);
        assert!(out.snapshot.engaged);
        assert!(out.snapshot.manual.active);

        e.set_paused(true);
        let out = e.tick(now + Duration::from_secs(1));
        assert!(!out.snapshot.engaged);
        assert!(
            !out.snapshot.manual.active,
            "pause stops the manual session"
        );
        assert_eq!(out.snapshot.title, "Ember·Paused");
        assert_eq!(out.snapshot.status_word, "Paused");

        e.set_paused(false);
        let out = e.tick(now + Duration::from_secs(2));
        assert!(!out.snapshot.engaged);
        assert_eq!(out.snapshot.title, "Ember·Idle");
    }

    #[test]
    fn manual_timer_expires_and_drops_the_hold() {
        let mut e = engine();
        let now = Instant::now();
        // Manual timers are wall-clock based (so "Until" can be DST-aware), so
        // pin the clock: `Instant` deltas alone would never expire them.
        e.unix_override = Some(1_000);
        e.start_manual_secs(61);

        assert!(e.tick(now).snapshot.engaged);
        e.unix_override = Some(1_060);
        assert!(e.tick(now + Duration::from_secs(1)).snapshot.engaged);
        e.unix_override = Some(1_061);
        let out = e.tick(now + Duration::from_secs(2));
        assert!(!out.snapshot.engaged);
        assert!(!out.snapshot.manual.active);
    }

    #[test]
    fn manual_until_uses_the_dst_aware_resolver() {
        let mut e = engine();
        let target = e.start_manual_until(23, 59);
        assert!(target.seconds > 0);
        assert!(target.seconds <= 86_400);
        assert!(target.label.starts_with("Today") || target.label.starts_with("Tomorrow"));
        assert_eq!(e.manual.mode, ManualMode::Until);
    }

    #[test]
    fn a_battery_guard_releases_the_hold_and_notifies() {
        let mut e = engine();
        let now = Instant::now();
        freeze_battery(&mut e, now);
        e.battery.present = true;
        e.battery.percent = Some(50);
        e.battery.plugged_in = false;
        e.start_manual_unlimited();
        assert!(e.tick(now).snapshot.engaged);

        // The battery drains below the fixed 15% floor.
        e.battery.percent = Some(9);
        let out = e.tick(now + Duration::from_secs(2));
        assert!(!out.snapshot.engaged);
        assert_eq!(out.snapshot.blocker, Some(Guard::BatteryLow));
        assert!(out.notifications.contains(&Notify::Battery));
        assert!(out.snapshot.blocker_detail.is_some());
    }

    #[test]
    fn battery_floor_and_saver_are_reported_with_reasons() {
        let mut e = engine();
        let now = Instant::now();
        freeze_battery(&mut e, now);
        e.battery.present = true;
        e.battery.percent = Some(10);
        e.start_manual_unlimited();
        let out = e.tick(now);
        assert!(!out.snapshot.engaged);
        assert_eq!(out.snapshot.blocker, Some(Guard::BatteryLow));
        assert!(out.snapshot.blocker_detail.unwrap().contains("below"));

        e.battery.percent = Some(90);
        e.battery.saver_on = true;
        let out = e.tick(now + Duration::from_secs(1));
        assert_eq!(out.snapshot.blocker, Some(Guard::BatterySaver));
    }

    #[test]
    fn lid_cap_latches_until_it_is_cleared() {
        let mut e = engine();
        e.settings.lid_proof = true;
        e.lid_cap_hours = 1;
        // Pretend a hold has been running for two hours. The hold is never
        // passed to the real power API in this test.
        e.lid_hold = Some(LidHold {
            scheme: crate::lid::GuidData::from_guid(&windows::core::GUID::from_u128(1)),
            ac: 1,
            dc: 1,
            started_unix: 0,
            owner_pid: 0,
        });
        e.lid_engaged_unix = Some(now_unix().saturating_sub(7_200));

        let now = now_unix();
        assert!(e.lid_capped(now, true, false), "2h past a 1h cap");
        e.lid_cap_tripped = true;
        assert!(
            e.lid_capped(now, true, false),
            "the latch keeps the cap tripped"
        );
        assert!(
            !e.lid_capped(now, false, false),
            "nothing wants awake, so the cap no longer matters"
        );

        e.clear_lid_cap();
        assert!(!e.lid_cap_tripped);
    }

    #[test]
    fn the_lid_cap_only_releases_the_lid_override_not_the_whole_hold() {
        // The critical review finding: once the cap tripped, `want` collapsed
        // and the OS hold was dropped while agents were still working — the
        // machine could sleep mid-session. The cap must only hand the lid
        // action back; the keep-awake hold continues.
        let mut e = engine();
        e.settings.lid_proof = true;
        e.capabilities.lid_present = true;
        e.lid_cap_hours = 1;
        e.start_manual_unlimited();
        e.lid_hold = Some(LidHold {
            scheme: crate::lid::GuidData::from_guid(&windows::core::GUID::from_u128(1)),
            ac: 1,
            dc: 1,
            started_unix: 0,
            owner_pid: 0,
        });
        e.lid_engaged_unix = Some(now_unix().saturating_sub(7_200));

        let out = e.tick(Instant::now());
        assert!(
            out.snapshot.want_awake,
            "the keep-awake hold continues past the lid cap"
        );
        assert!(out.snapshot.engaged);
        assert!(e.lid_cap_tripped, "the cap latch stays tripped");
        assert!(
            !out.snapshot.lid.held,
            "the lid override itself was released"
        );
        assert!(e.lid_hold.is_none());
    }

    #[test]
    fn a_machine_without_a_lid_never_reports_a_hold() {
        let mut e = engine();
        e.capabilities.lid_present = false;
        e.settings.lid_proof = true;
        e.start_manual_unlimited();
        let out = e.tick(Instant::now());
        assert!(out.snapshot.lid.note.contains("no lid switch"));
        assert!(!out.snapshot.lid.held);
    }

    #[test]
    fn snapshots_are_emitted_at_most_once_a_second() {
        let mut e = engine();
        let now = Instant::now();
        // Anchor the countdown to a pinned wall clock so "a new second" is
        // deterministic without sleeping.
        e.unix_override = Some(10_000);
        e.start_manual_secs(600);

        assert!(e.tick(now).emit, "a real change emits");
        assert!(!e.tick(now + Duration::from_millis(200)).emit);
        assert!(!e.tick(now + Duration::from_millis(900)).emit);
        // The countdown changed, and a second has passed, so it emits again.
        e.unix_override = Some(10_001);
        assert!(e.tick(now + Duration::from_millis(1_100)).emit);
    }

    #[test]
    fn chrome_changes_only_when_the_title_changes() {
        let mut e = engine();
        let now = Instant::now();
        let first = e.tick(now);
        assert!(first.chrome_changed);
        assert!(!e.tick(now + Duration::from_secs(1)).chrome_changed);
    }

    #[test]
    fn turning_lid_proof_off_mid_hold_releases_the_lid_override() {
        // The reported bug: switching lid-proof off while Ember is still holding
        // the PC awake used to leave the Windows lid action on "Do nothing"
        // until the whole hold ended. The pure decision below is what `tick`
        // consults at the top of its engage branch; here we prove it releases
        // the override even though the hold itself is still wanted.
        assert!(should_release_lid(false, true, false, true, true));
        assert!(should_release_lid(true, false, false, true, true));
        assert!(should_release_lid(true, true, true, true, true));
        assert!(!should_release_lid(true, true, false, true, true));
        assert!(!should_release_lid(false, true, false, false, true));

        // And the engine end of the contract: a wanted manual hold no longer
        // warrants a lid override once lid-proof is off.
        let mut e = engine();
        e.settings.lid_proof = false;
        e.capabilities.lid_present = true;
        e.start_manual_unlimited();
        let out = e.tick(Instant::now());
        assert!(out.snapshot.want_awake, "the manual hold is still wanted");
        assert!(
            should_release_lid(
                e.settings.lid_proof,
                e.capabilities.lid_present,
                false,
                true,
                true,
            ),
            "a held lid override must be released even while the hold continues"
        );
    }

    #[test]
    fn lid_proof_stays_engaged_while_it_is_still_warranted() {
        assert!(!should_release_lid(true, true, false, true, true));
        assert!(!should_release_lid(true, true, false, false, true));
    }

    #[test]
    fn a_lid_hold_is_released_when_the_charger_requirement_is_unmet() {
        // With `require_charger_for_lid`, unplugging releases the override while
        // the plain keep-awake hold continues.
        assert!(should_release_lid(true, true, false, true, false));
        // Plugging back in keeps it (and re-engages on the next tick).
        assert!(!should_release_lid(true, true, false, true, true));
        // No hold means there is nothing to release, charger or not.
        assert!(!should_release_lid(true, true, false, false, false));
    }

    #[test]
    fn manual_sessions_work_with_every_agent_switched_off() {
        let mut e = engine();
        e.settings.watching = false;
        e.start_manual_secs(600);
        let out = e.tick(Instant::now());
        assert!(out.snapshot.engaged);
        assert_eq!(out.snapshot.reason, "Manual session");
    }

    #[test]
    fn timed_pause_counts_down_and_resumes_automatically() {
        let mut e = engine();
        let now = Instant::now();
        e.unix_override = Some(5_000);
        e.settings.watching = true;
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("p1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now,
        );
        e.tick(now);
        assert!(e.tick(now + Duration::from_secs(1)).snapshot.engaged);

        e.pause_for(1_800);
        let out = e.tick(now + Duration::from_secs(2));
        assert!(!out.snapshot.engaged);
        assert!(out.snapshot.paused);
        assert_eq!(out.snapshot.paused_remaining_secs, Some(1_800));
        assert_eq!(out.snapshot.paused_countdown.as_deref(), Some("30:00"));

        e.unix_override = Some(6_800);
        let out = e.tick(now + Duration::from_secs(3));
        assert!(!out.snapshot.paused, "timed pause expired");
        assert!(
            out.snapshot.want_awake,
            "working session wants awake after pause expires"
        );
        let out_engaged = e.tick(now + Duration::from_secs(4));
        assert!(
            out_engaged.snapshot.engaged,
            "working session re-engages after pause expires and 1s visibility gate"
        );
    }

    #[test]
    fn build_number_comparison_and_parsing() {
        assert_eq!(parse_build_number("19045"), Some(19045));
        assert_eq!(parse_build_number("22000"), Some(22000));
        assert_eq!(parse_build_number("22621"), Some(22621));
        assert_eq!(parse_build_number("26100"), Some(26100));
        assert_eq!(parse_build_number("26200"), Some(26200));
        assert_eq!(parse_build_number("11 (26100)"), Some(26100));
        assert_eq!(parse_build_number("10.0.22621"), Some(22621));

        assert!(!is_windows_11_or_greater(19045));
        assert!(is_windows_11_or_greater(22000));
        assert!(is_windows_11_or_greater(22621));
        assert!(is_windows_11_or_greater(26100));
        assert!(is_windows_11_or_greater(26200));
        assert!(is_windows_11_or_greater(28000));
    }

    #[test]
    fn fake_clock_startup_cpu_spike_never_engages() {
        use crate::agents::process::{CPU_SAMPLE_CAP, IDLE_HOLD, advance_hysteresis};
        let t0 = Instant::now();
        // Startup spike: a single reading far above the floor.
        let (working, energy, below) = advance_hysteresis(false, 0.0, None, 45.0, IDLE_HOLD, t0);
        // One sample alone is never enough.
        assert!(!working);
        assert_eq!(energy, CPU_SAMPLE_CAP);
        assert_eq!(below, None);

        // Next sample is quiet -> the capped spike decays away.
        let (working2, energy2, _) = advance_hysteresis(
            working,
            energy,
            below,
            0.5,
            IDLE_HOLD,
            t0 + Duration::from_secs(2),
        );
        assert!(!working2);
        assert_eq!(energy2, 0.0);
    }

    #[test]
    fn fake_clock_sustained_activity_engages_after_configured_time() {
        use crate::agents::process::{CPU_ENERGY, IDLE_HOLD, advance_hysteresis};
        let t0 = Instant::now();
        let (mut working, mut energy, mut below) = (false, 0.0, None);
        for i in 0..2u64 {
            let last = i == 1;
            (working, energy, below) = advance_hysteresis(
                working,
                energy,
                below,
                15.0 + i as f32,
                IDLE_HOLD,
                t0 + Duration::from_secs(2 * i),
            );
            assert_eq!(working, last, "engages exactly when the budget fills");
        }
        assert!(working, "sustained samples above the floor engage");
        assert_eq!(energy, CPU_ENERGY);
        assert_eq!(below, None);
    }

    #[test]
    fn engage_flips_and_notifies_at_one_second_and_subsecond_blips_are_silent() {
        // Sub-second blips (<1s) must produce neither an "Ember is awake" toast
        // nor a phantom "finished" toast, while real turns flip visible state
        // and notify together at 1s.
        let mut e = engine();
        e.settings.watching = true;
        let now = Instant::now();
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::Codex,
                event: HookEvent::Working,
                session_id: Some("short".into()),
                cwd: Some("C:\\work\\boxed".into()),
                pid: None,
                ts: 0,
            },
            now,
        );

        // 0..900ms: still inside the 1s visibility delay -> silent.
        for ms in [0u64, 400, 900] {
            let out = e.tick(now + Duration::from_millis(ms));
            assert!(out.notifications.is_empty(), "no toast at {ms}ms");
            assert!(!out.snapshot.engaged, "not user-visible yet at {ms}ms");
        }

        // The agent goes idle before the 1s delay elapses.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::Codex,
                event: HookEvent::Idle,
                session_id: Some("short".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_millis(900),
        );
        e.grace_secs = 0;
        let out = e.tick(now + Duration::from_millis(950));
        assert!(
            out.notifications.is_empty(),
            "a sub-second blip must not produce a phantom release toast"
        );
        assert!(!out.snapshot.engaged);
    }

    #[test]
    fn fake_clock_brief_flapping_stays_silent() {
        let mut e = engine();
        e.settings.watching = true;
        let now = Instant::now();

        // Agent begins working
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("flap".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now,
        );
        let out1 = e.tick(now);
        // Under 1s: sleep blocker is engaged, but no toast, no chime, snapshot.engaged = false
        assert!(out1.notifications.is_empty());
        assert!(!out1.snapshot.engaged);

        // Tick at 500ms
        let out2 = e.tick(now + Duration::from_millis(500));
        assert!(out2.notifications.is_empty());
        assert!(!out2.snapshot.engaged);

        // Flap ends at 800ms before reaching 1s visibility threshold
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Idle,
                session_id: Some("flap".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_millis(800),
        );
        e.grace_secs = 0;
        let out3 = e.tick(now + Duration::from_millis(900));
        // Flap ended early: silent, zero notifications, no finish tone, no engage tone!
        assert!(out3.notifications.is_empty());
        assert!(!out3.snapshot.engaged);
    }

    #[test]
    fn short_hold_bursts_flip_visible_state_without_rechiming() {
        let mut e = engine();
        e.settings.watching = true;
        e.grace_secs = 15;
        let now = Instant::now();

        // First turn engages at +1s and fires Notify::Engaged: the episode
        // starts here and its window is NOTIFY_EPISODE_DEBOUNCE (60s).
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("s1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now,
        );
        e.tick(now);
        let out_engage1 = e.tick(now + Duration::from_secs(1));
        assert!(out_engage1.snapshot.engaged);
        assert_eq!(
            out_engage1.notifications,
            vec![Notify::AgentStarted {
                label: "Claude Code".into()
            }]
        );
        assert_eq!(
            out_engage1.toasts,
            vec![Notify::AgentStarted {
                label: "Claude Code".into()
            }]
        );

        // The turn ends at +2s. Release immediately, while keeping chimes debounced.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::End,
                session_id: Some("s1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_secs(2),
        );
        let out_hold = e.tick(now + Duration::from_secs(2));
        assert!(!out_hold.snapshot.engaged);
        assert!(out_hold.notifications.is_empty());
        assert_eq!(
            out_hold.toasts,
            vec![Notify::AllFinished {
                source: FinishSource::Agent,
                label: Some("Claude Code".into())
            }]
        );

        // Release once grace + floor lapse (+18s+): still inside the episode,
        // so the finish chime is suppressed — only the visible state drops.
        let out_floor = e.tick(now + Duration::from_secs(18));
        assert!(out_floor.toasts.is_empty());
        assert!(out_floor.notifications.is_empty());
        let out_release = e.tick(now + Duration::from_secs(23));
        assert!(!out_release.snapshot.engaged);
        assert!(
            out_release.notifications.is_empty(),
            "short hold: finish chime suppressed inside the episode"
        );

        // Re-engage at +24s: visible flip after 1s, no engage chime either.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("s2".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_secs(24),
        );
        e.tick(now + Duration::from_secs(24));
        let out_reengage = e.tick(now + Duration::from_secs(25));
        assert!(
            out_reengage.snapshot.engaged,
            "visible state still flips after 1s"
        );
        assert!(
            out_reengage.notifications.is_empty(),
            "still the same episode: no engage chime"
        );

        // The second hold ends quietly inside the same episode.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::End,
                session_id: Some("s2".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_secs(26),
        );
        e.tick(now + Duration::from_secs(27));
        e.tick(now + Duration::from_secs(40));
        let out_quiet = e.tick(now + Duration::from_secs(45));
        assert!(!out_quiet.snapshot.engaged);
        assert!(out_quiet.notifications.is_empty());

        // A fresh engage well past the episode window (+70s) chimes again.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("s3".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now + Duration::from_secs(70),
        );
        e.tick(now + Duration::from_secs(70));
        let out_fresh = e.tick(now + Duration::from_secs(71));
        assert!(out_fresh.snapshot.engaged);
        assert_eq!(
            out_fresh.notifications,
            vec![Notify::AgentStarted {
                label: "Claude Code".into()
            }]
        );
    }

    #[test]
    fn manual_hold_keeps_display_awake_and_reasserts_after_power_transitions() {
        let mut e = engine();
        e.settings.keep_display_on = false;
        let now = Instant::now();
        e.start_manual_secs(1_800);

        let out = e.tick(now);
        assert!(out.snapshot.engaged);
        assert!(
            e.sleep_blocker().keeps_display(),
            "manual hold must request DisplayRequired even when keep_display_on is false"
        );
        assert!(e.sleep_blocker().holds_execution());
        assert!(out.snapshot.display.display_kept_on);
        let gen1 = e.sleep_blocker().generation();

        POWER_REASSERT.store(true, Ordering::Relaxed);
        e.tick(now + Duration::from_secs(1));
        assert!(
            e.sleep_blocker().generation() > gen1,
            "power transitions must refresh the OS power request"
        );

        e.stop_manual();
        e.tick(now + Duration::from_secs(2));
        assert!(!e.sleep_blocker().is_engaged());
        assert!(!e.sleep_blocker().keeps_display());
    }

    #[test]
    fn agent_hold_respects_keep_display_setting_while_holding_execution() {
        let mut e = engine();
        e.settings.watching = true;
        e.settings.keep_display_on = false;
        let now = Instant::now();
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("disp".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            now,
        );
        e.tick(now);
        let out = e.tick(now + Duration::from_secs(1));
        assert!(out.snapshot.engaged);
        assert!(e.sleep_blocker().holds_execution());
        assert!(!e.sleep_blocker().keeps_display());
        assert!(!out.snapshot.display.display_kept_on);

        e.settings.keep_display_on = true;
        let out2 = e.tick(now + Duration::from_secs(2));
        assert!(e.sleep_blocker().keeps_display());
        assert!(out2.snapshot.display.display_kept_on);
    }

    #[test]
    fn poll_cadence_constants_match_fast_detection_targets() {
        assert_eq!(VISIBILITY_HOLD_DELAY, Duration::from_secs(1));
        assert_eq!(NOTIFY_EPISODE_DEBOUNCE, Duration::from_secs(60));
        assert_eq!(RELEASE_FLOOR, Duration::ZERO);
        assert_eq!(AGENT_INFO_POLL, Duration::from_secs(5));
        assert_eq!(AGENT_INFO_IDLE_POLL, Duration::from_secs(60));
    }

    #[test]
    fn manual_hold_is_paused_while_battery_saver_is_on_and_resumes_when_off() {
        let mut e = engine();
        let now = Instant::now();
        e.battery = BatteryStatus {
            present: true,
            percent: Some(50),
            plugged_in: false,
            saver_on: true,
        };
        freeze_battery(&mut e, now);

        // Starting a manual hold while Battery Saver is ON must NOT engage the OS hold.
        e.start_manual_secs(1800);
        let out = e.tick(now);
        assert!(out.snapshot.manual.active);
        assert_eq!(out.snapshot.blocker, Some(Guard::BatterySaver));
        assert!(!out.snapshot.want_awake);
        assert!(!out.snapshot.engaged);
        assert!(!e.sleep_blocker().is_engaged());

        // Turning Battery Saver OFF automatically resumes the manual hold.
        e.battery.saver_on = false;
        let t1 = now + Duration::from_secs(2);
        freeze_battery(&mut e, t1);
        let out = e.tick(t1);
        assert!(out.snapshot.manual.active);
        assert_eq!(out.snapshot.blocker, None);
        assert!(out.snapshot.want_awake);
        assert!(out.snapshot.engaged);
        assert!(e.sleep_blocker().is_engaged());

        // Turning Battery Saver ON again immediately releases the OS hold.
        e.battery.saver_on = true;
        let t2 = now + Duration::from_secs(4);
        freeze_battery(&mut e, t2);
        let out = e.tick(t2);
        assert!(out.snapshot.manual.active);
        assert_eq!(out.snapshot.blocker, Some(Guard::BatterySaver));
        assert!(!out.snapshot.want_awake);
        assert!(!out.snapshot.engaged);
        assert!(!e.sleep_blocker().is_engaged());
    }

    #[test]
    fn abrupt_process_kill_immediately_releases_working_agent_hold() {
        let mut e = engine();
        e.settings.watching = true;
        let t0 = Instant::now();
        freeze_battery(&mut e, t0);

        // OpenCode starts working with PID 9123, observed live in the process table.
        e.alive.insert(9123);
        e.pid_identities.insert(9123, 5000);
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::OpenCode,
                event: HookEvent::Working,
                session_id: Some("ses_kill".into()),
                cwd: Some("C:\\work\\project".into()),
                pid: Some(9123),
                ts: 0,
            },
            t0,
        );
        e.tick(t0);
        let t1 = t0 + Duration::from_secs(2);
        freeze_battery(&mut e, t1);
        let out = e.tick(t1);
        assert!(out.snapshot.engaged);
        assert_eq!(out.snapshot.agents_working, 1);
        assert!(e.sleep_blocker().is_engaged());

        // Abrupt kill (Task Manager / shell command): PID 9123 vanishes with no
        // End/Idle hook. On the very next tick (1s later, well below PID_GRACE),
        // the session must disappear and the OS power hold must release immediately.
        e.alive.remove(&9123);
        e.pid_identities.remove(&9123);
        let t2 = t1 + Duration::from_secs(1);
        freeze_battery(&mut e, t2);
        let out = e.tick(t2);
        assert_eq!(out.snapshot.agents_working, 0);
        assert!(out.snapshot.sessions.is_empty());
        assert!(!out.snapshot.want_awake);
        assert!(!out.snapshot.engaged);
        assert!(!e.sleep_blocker().is_engaged());
    }

    #[test]
    fn watch_toggle_releases_and_reengages_and_lid_settings_clear_stale_errors() {
        let mut e = engine();
        e.settings.watching = true;
        let t0 = Instant::now();
        freeze_battery(&mut e, t0);

        e.alive.insert(4444);
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("watch-toggle".into()),
                cwd: Some("C:\\work\\repo".into()),
                pid: Some(4444),
                ts: 0,
            },
            t0,
        );
        e.tick(t0);
        let t1 = t0 + Duration::from_secs(2);
        freeze_battery(&mut e, t1);
        assert!(e.tick(t1).snapshot.engaged);

        // Turning Watch for agents OFF releases immediately while keeping the session visible.
        e.settings.watching = false;
        let t2 = t1 + Duration::from_secs(1);
        freeze_battery(&mut e, t2);
        let off = e.tick(t2);
        assert!(!off.snapshot.engaged);
        assert!(!e.sleep_blocker().is_engaged());

        // Turning Watch for agents back ON immediately re-engages.
        e.settings.watching = true;
        let t3 = t2 + Duration::from_secs(1);
        freeze_battery(&mut e, t3);
        e.tick(t3);
        let t4 = t3 + Duration::from_secs(2);
        freeze_battery(&mut e, t4);
        assert!(e.tick(t4).snapshot.engaged);

        // Changing lid settings clears any stale lid error and retry backoff.
        e.lid_error = Some("temporary policy error".into());
        e.lid_retry_after = Some(t4 + Duration::from_secs(30));
        e.lid_cap_tripped = true;
        let mut next = e.settings.clone();
        next.lid_proof = true;
        e.apply_settings(next);
        assert!(e.lid_error.is_none());
        assert!(e.lid_retry_after.is_none());

        let mut disable = e.settings.clone();
        disable.lid_proof = false;
        e.apply_settings(disable);
        assert!(!e.lid_cap_tripped);
    }

    #[test]
    fn starting_a_manual_hold_while_paused_unpauses_and_engages() {
        let mut e = engine();
        let t0 = Instant::now();
        freeze_battery(&mut e, t0);
        e.pause_for(1800);
        let paused = e.tick(t0);
        assert!(paused.snapshot.paused);
        assert!(!paused.snapshot.engaged);

        e.start_manual_secs(1800);
        let t1 = t0 + Duration::from_secs(1);
        freeze_battery(&mut e, t1);
        let held = e.tick(t1);
        assert!(!held.snapshot.paused);
        assert!(held.snapshot.manual.active);
        assert!(held.snapshot.engaged);
    }

    #[test]
    fn command_hold_is_independent_of_manual_and_agent_holds() {
        let mut e = engine();
        e.settings.watching = true;
        let t0 = Instant::now();
        e.unix_override = Some(5_000);
        freeze_battery(&mut e, t0);

        // Start manual + agent + command hold together.
        e.start_manual_secs(3_600);
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("coexist".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            t0,
        );
        let hold = e
            .start_command_hold(Some(600), Some("npm run build"), None, false)
            .unwrap();

        let out = e.tick(t0);
        assert!(out.snapshot.engaged);
        assert!(out.snapshot.manual.active);
        assert_eq!(out.snapshot.agents_working, 1);
        assert_eq!(out.snapshot.command_holds.len(), 1);

        // Ending the command hold leaves manual and agent holds active.
        let end = e.end_command_hold(Some(&hold.id), false);
        assert!(!end.already_ended);
        let out = e.tick(t0 + Duration::from_secs(1));
        assert!(out.snapshot.engaged);
        assert!(out.snapshot.manual.active);
        assert_eq!(out.snapshot.agents_working, 1);
        assert!(out.snapshot.command_holds.is_empty());

        // Start another command hold, then stop manual and agent: PC stays awake
        // solely on the command hold, and releases only once the command hold ends.
        let hold2 = e
            .start_command_hold(Some(600), Some("deploy"), None, false)
            .unwrap();
        e.stop_manual();
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::End,
                session_id: Some("coexist".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            t0 + Duration::from_secs(2),
        );
        let out = e.tick(t0 + Duration::from_secs(2));
        assert!(out.snapshot.engaged);
        assert!(!out.snapshot.manual.active);
        assert_eq!(out.snapshot.agents_working, 0);
        assert_eq!(out.snapshot.command_holds.len(), 1);

        e.end_command_hold(Some(&hold2.id), false);
        let out = e.tick(t0 + Duration::from_secs(3));
        assert!(!out.snapshot.engaged);
        assert!(!e.sleep_blocker().is_engaged());
    }

    #[test]
    fn command_hold_expires_on_timer_and_when_watched_pid_exits() {
        let mut e = engine();
        let t0 = Instant::now();
        e.unix_override = Some(10_000);
        e.pid_alive_override = Some(HashSet::from([4242]));
        freeze_battery(&mut e, t0);

        let timed = e
            .start_command_hold(Some(120), Some("build"), None, false)
            .unwrap();
        let watched = e
            .start_command_hold(Some(3_600), Some("server"), Some(4242), false)
            .unwrap();
        assert!(e.tick(t0).snapshot.engaged);
        assert_eq!(e.command_holds.len(), 2);

        // Timed hold expires at 10_120 while PID hold remains active.
        e.unix_override = Some(10_120);
        let out = e.tick(t0 + Duration::from_secs(1));
        assert!(out.snapshot.engaged);
        assert_eq!(out.snapshot.command_holds.len(), 1);
        assert_eq!(out.snapshot.command_holds[0].id, watched.id);
        assert!(e.command_holds.get(&timed.id).is_none());

        // Watched PID exits -> command hold drops immediately.
        e.pid_alive_override = Some(HashSet::new());
        let out = e.tick(t0 + Duration::from_secs(2));
        assert!(!out.snapshot.engaged);
        assert!(out.snapshot.command_holds.is_empty());
    }

    #[test]
    fn guards_and_pause_apply_to_command_holds() {
        let mut e = engine();
        let t0 = Instant::now();
        e.unix_override = Some(20_000);
        freeze_battery(&mut e, t0);
        e.battery.present = true;
        e.battery.percent = Some(80);
        e.battery.plugged_in = false;

        e.start_command_hold(Some(1_800), Some("cargo test"), None, false)
            .unwrap();
        assert!(e.tick(t0).snapshot.engaged);

        // Battery drops below floor -> command hold is vetoed.
        e.battery.percent = Some(10);
        let low = e.tick(t0 + Duration::from_secs(1));
        assert!(!low.snapshot.engaged);
        assert_eq!(low.snapshot.blocker, Some(Guard::BatteryLow));

        // Battery recovers, then Battery Saver turns on -> vetoed.
        e.battery.percent = Some(80);
        e.battery.saver_on = true;
        let saver = e.tick(t0 + Duration::from_secs(2));
        assert!(!saver.snapshot.engaged);
        assert_eq!(saver.snapshot.blocker, Some(Guard::BatterySaver));

        // Saver off -> resumes, then Pause releases everything.
        e.battery.saver_on = false;
        assert!(e.tick(t0 + Duration::from_secs(3)).snapshot.engaged);
        e.set_paused(true);
        let paused = e.tick(t0 + Duration::from_secs(4));
        assert!(!paused.snapshot.engaged);
        assert!(!e.sleep_blocker().is_engaged());
    }

    #[test]
    fn notifications_distinguish_sources_and_coalesce_final_release() {
        let mut e = engine();
        e.settings.watching = true;
        let t0 = Instant::now();
        e.unix_override = Some(30_000);
        freeze_battery(&mut e, t0);

        // 1. Agent starts -> AgentStarted notification with agent display name.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("n1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            t0,
        );
        e.tick(t0);
        let out1 = e.tick(t0 + Duration::from_secs(1));
        assert_eq!(
            out1.toasts,
            vec![Notify::AgentStarted {
                label: "Claude Code".into()
            }]
        );

        // 2. Command hold starts while agent is working -> CommandStarted.
        let hold = e
            .start_command_hold(Some(3_600), Some("npm run build"), None, false)
            .unwrap();
        let out2 = e.tick(t0 + Duration::from_secs(2));
        assert!(matches!(
            out2.toasts.as_slice(),
            [Notify::CommandStarted { label, .. }] if label == "npm run build"
        ));

        // 3. Agent finishes while command hold is still active -> AgentFinished (not AllFinished).
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::End,
                session_id: Some("n1".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            t0 + Duration::from_secs(3),
        );
        let out3 = e.tick(t0 + Duration::from_secs(3));
        assert!(out3.snapshot.engaged);
        assert_eq!(
            out3.toasts,
            vec![Notify::AgentFinished {
                label: "Claude Code".into()
            }]
        );

        // 4. Last hold (command hold) ends -> ONE single AllFinished toast.
        e.end_command_hold(Some(&hold.id), false);
        let out4 = e.tick(t0 + Duration::from_secs(4));
        assert!(!out4.snapshot.engaged);
        assert_eq!(out4.toasts.len(), 1);
        assert!(matches!(
            out4.toasts[0],
            Notify::AllFinished {
                source: FinishSource::Command,
                ..
            }
        ));
    }

    #[test]
    fn simultaneous_end_of_multiple_sources_produces_one_coalesced_toast() {
        let mut e = engine();
        e.settings.watching = true;
        let t0 = Instant::now();
        e.unix_override = Some(40_000);
        freeze_battery(&mut e, t0);

        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::Working,
                session_id: Some("sim".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            t0,
        );
        let hold = e
            .start_command_hold(Some(3_600), Some("deploy"), None, false)
            .unwrap();
        e.tick(t0);
        e.tick(t0 + Duration::from_secs(1));

        // End both the agent and command hold before the next tick.
        e.registry.on_hook(
            HookMessage {
                agent: AgentId::ClaudeCode,
                event: HookEvent::End,
                session_id: Some("sim".into()),
                cwd: None,
                pid: None,
                ts: 0,
            },
            t0 + Duration::from_secs(2),
        );
        e.end_command_hold(Some(&hold.id), false);

        let out = e.tick(t0 + Duration::from_secs(2));
        assert!(!out.snapshot.engaged);
        assert_eq!(
            out.toasts,
            vec![Notify::AllFinished {
                source: FinishSource::Mixed,
                label: None
            }]
        );
    }

    #[test]
    fn pre_end_warning_fires_once_at_five_minutes_resets_on_extend_and_skips_short_holds() {
        let mut e = engine();
        let t0 = Instant::now();
        e.unix_override = Some(50_000);
        freeze_battery(&mut e, t0);

        // Short 6-minute hold (<10m): skips pre-end warning entirely.
        e.start_manual_secs(360);
        e.tick(t0);
        e.unix_override = Some(50_000 + 120); // 4 minutes left
        let short_out = e.tick(t0 + Duration::from_secs(1));
        assert!(
            !short_out
                .toasts
                .iter()
                .any(|n| matches!(n, Notify::PreEndWarning { .. })),
            "very short hold must skip pre-end warning"
        );
        e.stop_manual();
        e.tick(t0 + Duration::from_secs(2));

        // 30-minute command hold: warns once at 5 minutes left, resets when extended.
        e.unix_override = Some(60_000);
        let hold = e
            .start_command_hold(Some(1_800), Some("release build"), None, false)
            .unwrap();
        e.tick(t0 + Duration::from_secs(3));

        // 6 minutes remaining -> no warning yet.
        e.unix_override = Some(60_000 + 1_440);
        let before = e.tick(t0 + Duration::from_secs(4));
        assert!(
            !before
                .toasts
                .iter()
                .any(|n| matches!(n, Notify::PreEndWarning { .. }))
        );

        // 5 minutes remaining -> fires once.
        e.unix_override = Some(60_000 + 1_500);
        let warn = e.tick(t0 + Duration::from_secs(5));
        assert_eq!(
            warn.toasts,
            vec![Notify::PreEndWarning {
                label: "release build".into(),
                mins_left: 5
            }]
        );

        // 4 minutes remaining -> does not repeat.
        e.unix_override = Some(60_000 + 1_560);
        let repeat = e.tick(t0 + Duration::from_secs(6));
        assert!(
            !repeat
                .toasts
                .iter()
                .any(|n| matches!(n, Notify::PreEndWarning { .. }))
        );

        // Extend by 30m -> resets warning, then warns again at 5m before new end.
        e.extend_command_hold(Some(&hold.id), 1_800).unwrap();
        e.tick(t0 + Duration::from_secs(7));
        e.unix_override = Some(60_000 + 3_600 - 300);
        let warn_again = e.tick(t0 + Duration::from_secs(8));
        assert_eq!(
            warn_again.toasts,
            vec![Notify::PreEndWarning {
                label: "release build".into(),
                mins_left: 5
            }]
        );
    }
}
