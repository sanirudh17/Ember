//! Command holds: the third independent hold source alongside agent hooks and
//! the user's manual hold.
//!
//! Every command hold has an id, a label, and a mandatory expiry (default 2h,
//! maximum 12h). Command holds can also watch a process PID (`--pid N`) or be
//! bound to an open CLI pipe connection (`ember run`), dropping automatically
//! if the process or connection disappears.

use serde::{Deserialize, Serialize};

/// Default command hold duration when `--for` is omitted (2 hours).
pub const DEFAULT_COMMAND_HOLD_SECS: u64 = 2 * 3_600;
/// Hard maximum remaining duration for any single command hold (12 hours).
pub const MAX_COMMAND_HOLD_SECS: u64 = 12 * 3_600;
/// Minimum valid command hold duration (1 second).
pub const MIN_COMMAND_HOLD_SECS: u64 = 1;
/// Hard ceiling on concurrent command holds so runaway scripts cannot exhaust memory.
pub const MAX_ACTIVE_COMMAND_HOLDS: usize = 64;
/// Maximum stored length for a command hold label.
pub const MAX_LABEL_LEN: usize = 120;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandHold {
    pub id: String,
    pub label: String,
    pub started_unix: u64,
    /// Every command hold expires on its own; never unbounded.
    pub ends_unix: u64,
    pub total_secs: u64,
    pub pid: Option<u32>,
    /// Process creation timestamp (100ns FILETIME ticks) captured at start so
    /// Windows PID reuse does not keep an expired process hold alive.
    #[serde(skip)]
    pub pid_birth: Option<u64>,
    /// True for `ember run` holds tied to an open named-pipe connection.
    pub connection_bound: bool,
    /// True when started with `--display` so the screen stays lit even if
    /// global `keep_display_on` is disabled.
    #[serde(default)]
    pub keep_display: bool,
    /// True once the 5-minute pre-end warning notification has fired for this
    /// hold's current expiry window. Reset whenever the hold is extended.
    #[serde(skip)]
    pub pre_end_warned: bool,
}

impl CommandHold {
    pub fn remaining(&self, now_unix: u64) -> u64 {
        self.ends_unix.saturating_sub(now_unix)
    }

    pub fn expired(&self, now_unix: u64) -> bool {
        now_unix >= self.ends_unix
    }
}

/// Sanitize a user-supplied label: collapse whitespace/newlines and bound length.
pub fn sanitize_label(raw: Option<&str>, pid: Option<u32>) -> String {
    if let Some(text) = raw {
        let cleaned: String = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !cleaned.is_empty() {
            let mut out = String::new();
            for ch in cleaned.chars() {
                if out.len() + ch.len_utf8() > MAX_LABEL_LEN {
                    break;
                }
                out.push(ch);
            }
            return out;
        }
    }
    match pid {
        Some(p) => format!("PID {p}"),
        None => "Command hold".to_string(),
    }
}

/// Generate a short, URL/shell-safe hold identifier like `ch_a1b2c3d4`.
pub fn generate_id() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let mut out = String::with_capacity(11);
    out.push_str("ch_");
    for _ in 0..8 {
        let nibble: u8 = rng.random_range(0..16);
        out.push(std::char::from_digit(u32::from(nibble), 16).unwrap_or('0'));
    }
    out
}

/// Collection of active command holds owned by [`super::Engine`].
#[derive(Clone, Debug, Default)]
pub struct CommandHolds {
    holds: Vec<CommandHold>,
}

/// Result of ending one or more command holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndOutcome {
    pub ended: Vec<CommandHold>,
    pub already_ended: bool,
}

impl CommandHolds {
    pub fn new() -> Self {
        Self { holds: Vec::new() }
    }

    pub fn is_active(&self) -> bool {
        !self.holds.is_empty()
    }

    pub fn any_keep_display(&self) -> bool {
        self.holds.iter().any(|h| h.keep_display)
    }

    pub fn set_keep_display(&mut self, id: &str, keep_display: bool) {
        if let Some(hold) = self.holds.iter_mut().find(|h| h.id == id) {
            hold.keep_display = keep_display;
        }
    }

    pub fn len(&self) -> usize {
        self.holds.len()
    }

    pub fn is_empty(&self) -> bool {
        self.holds.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &CommandHold> {
        self.holds.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut CommandHold> {
        self.holds.iter_mut()
    }

    pub fn get(&self, id: &str) -> Option<&CommandHold> {
        self.holds.iter().find(|h| h.id == id)
    }

    /// Start a new command hold. Starting twice is always safe and creates an
    /// independent hold with its own ID.
    pub fn start(
        &mut self,
        now_unix: u64,
        duration_secs: Option<u64>,
        label: Option<&str>,
        pid: Option<u32>,
        pid_birth: Option<u64>,
        connection_bound: bool,
    ) -> Result<CommandHold, String> {
        if self.holds.len() >= MAX_ACTIVE_COMMAND_HOLDS {
            return Err(format!(
                "Too many active command holds (limit is {MAX_ACTIVE_COMMAND_HOLDS}). End old holds first."
            ));
        }

        let secs = match duration_secs {
            Some(s) if s < MIN_COMMAND_HOLD_SECS => {
                return Err("Duration must be at least 1 second.".to_string());
            }
            Some(s) if s > MAX_COMMAND_HOLD_SECS => {
                return Err(format!(
                    "Duration exceeds the maximum command hold length of {}h.",
                    MAX_COMMAND_HOLD_SECS / 3_600
                ));
            }
            Some(s) => s,
            None => DEFAULT_COMMAND_HOLD_SECS,
        };

        let mut id = generate_id();
        while self.holds.iter().any(|h| h.id == id) {
            id = generate_id();
        }

        let hold = CommandHold {
            id,
            label: sanitize_label(label, pid),
            started_unix: now_unix,
            ends_unix: now_unix.saturating_add(secs),
            total_secs: secs,
            pid,
            pid_birth,
            connection_bound,
            keep_display: false,
            pre_end_warned: false,
        };
        self.holds.push(hold.clone());
        Ok(hold)
    }

    /// Extend an existing command hold by `add_secs`, capped so remaining time
    /// never exceeds [`MAX_COMMAND_HOLD_SECS`] from `now_unix`.
    ///
    /// When `id` is `None`, targets the most recently started non-connection-bound
    /// hold, or the sole active hold if only one exists.
    pub fn extend(
        &mut self,
        now_unix: u64,
        id: Option<&str>,
        add_secs: u64,
    ) -> Result<CommandHold, String> {
        if add_secs < MIN_COMMAND_HOLD_SECS {
            return Err("Extension duration must be at least 1 second.".to_string());
        }
        let idx = self.resolve_target_index(id).ok_or_else(|| match id {
            Some(id) => format!("Command hold '{id}' is not active."),
            None => "No active command hold to extend.".to_string(),
        })?;

        let hold = &mut self.holds[idx];
        let max_end = now_unix.saturating_add(MAX_COMMAND_HOLD_SECS);
        let base = hold.ends_unix.max(now_unix);
        let next_end = base.saturating_add(add_secs).min(max_end);
        let added = next_end.saturating_sub(hold.ends_unix);
        hold.ends_unix = next_end;
        hold.total_secs = hold.total_secs.saturating_add(added);
        // Extending resets the 5-minute pre-end warning whenever the new
        // deadline leaves more than 5 minutes remaining (or always if >0s added
        // pushed it past the threshold), so extending re-arms the warning cleanly.
        if hold.remaining(now_unix) > 300 || !hold.pre_end_warned {
            hold.pre_end_warned = false;
        }
        Ok(hold.clone())
    }

    /// End a command hold by `id`, or end all command holds if `all` is true.
    ///
    /// Ending an already-ended hold is NOT an error: returns `already_ended: true`.
    /// Never affects manual or agent holds.
    pub fn end(&mut self, id: Option<&str>, all: bool) -> EndOutcome {
        if all {
            let ended = std::mem::take(&mut self.holds);
            let already_ended = ended.is_empty();
            return EndOutcome {
                ended,
                already_ended,
            };
        }

        if let Some(target_id) = id {
            if let Some(pos) = self.holds.iter().position(|h| h.id == target_id) {
                let removed = self.holds.remove(pos);
                return EndOutcome {
                    ended: vec![removed],
                    already_ended: false,
                };
            }
            return EndOutcome {
                ended: Vec::new(),
                already_ended: true,
            };
        }

        // No id specified: prefer the most recent non-connection-bound hold so
        // `ember hold end` does not accidentally kill an unrelated `ember run`.
        if let Some(idx) = self.resolve_target_index(None) {
            let removed = self.holds.remove(idx);
            return EndOutcome {
                ended: vec![removed],
                already_ended: false,
            };
        }

        EndOutcome {
            ended: Vec::new(),
            already_ended: true,
        }
    }

    /// Remove holds that have expired or whose watched PID has exited (or been reused).
    /// Returns the removed holds so the caller can log/notify cleanly.
    pub fn prune<F>(&mut self, now_unix: u64, mut pid_alive: F) -> Vec<CommandHold>
    where
        F: FnMut(u32, Option<u64>) -> bool,
    {
        let mut removed = Vec::new();
        let mut i = 0;
        while i < self.holds.len() {
            let expired = self.holds[i].expired(now_unix);
            let dead_pid = !expired
                && self.holds[i]
                    .pid
                    .is_some_and(|pid| !pid_alive(pid, self.holds[i].pid_birth));
            if expired || dead_pid {
                removed.push(self.holds.remove(i));
            } else {
                i += 1;
            }
        }
        removed
    }

    fn resolve_target_index(&self, id: Option<&str>) -> Option<usize> {
        if let Some(id) = id {
            return self.holds.iter().position(|h| h.id == id);
        }
        if let Some(pos) = self.holds.iter().rposition(|h| !h.connection_bound) {
            return Some(pos);
        }
        if self.holds.len() == 1 {
            return Some(0);
        }
        None
    }
}

/// Check if a Windows process is currently running (and optionally matches its
/// original creation timestamp to catch PID reuse).
pub fn is_pid_alive(pid: u32, expected_birth: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    let Some(birth) = query_process_alive_birth(pid) else {
        return false;
    };
    match expected_birth {
        Some(expected) if expected > 0 && birth > 0 => birth == expected,
        _ => true,
    }
}

/// Query a live process's creation time in 100ns FILETIME ticks. Returns `None`
/// if the process does not exist or has already exited.
pub fn query_process_alive_birth(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut exit_code: u32 = 0;
        let still_running = GetExitCodeProcess(handle, &mut exit_code).is_ok()
            && exit_code == STILL_ACTIVE.0 as u32;
        if !still_running {
            let _ = CloseHandle(handle);
            return None;
        }
        let mut creation = FILETIME::default();
        let mut exit_t = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let birth = if GetProcessTimes(handle, &mut creation, &mut exit_t, &mut kernel, &mut user)
            .is_ok()
        {
            ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64)
        } else {
            0
        };
        let _ = CloseHandle(handle);
        Some(birth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_uses_default_duration_and_enforces_maximum() {
        let mut holds = CommandHolds::new();
        let h = holds
            .start(1_000, None, Some("npm run build"), None, None, false)
            .unwrap();
        assert!(h.id.starts_with("ch_"));
        assert_eq!(h.label, "npm run build");
        assert_eq!(h.total_secs, DEFAULT_COMMAND_HOLD_SECS);
        assert_eq!(h.ends_unix, 1_000 + DEFAULT_COMMAND_HOLD_SECS);

        let err = holds
            .start(1_000, Some(MAX_COMMAND_HOLD_SECS + 1), None, None, None, false)
            .unwrap_err();
        assert!(err.contains("12h"));

        assert!(holds.start(1_000, Some(0), None, None, None, false).is_err());
    }

    #[test]
    fn starting_twice_is_safe_and_creates_distinct_holds() {
        let mut holds = CommandHolds::new();
        let a = holds
            .start(1_000, Some(600), Some("build"), None, None, false)
            .unwrap();
        let b = holds
            .start(1_001, Some(1200), Some("test"), None, None, false)
            .unwrap();
        assert_ne!(a.id, b.id);
        assert_eq!(holds.len(), 2);
    }

    #[test]
    fn extend_caps_at_maximum_and_resets_pre_end_warning() {
        let mut holds = CommandHolds::new();
        let h = holds
            .start(1_000, Some(3_600), Some("deploy"), None, None, false)
            .unwrap();
        holds.holds[0].pre_end_warned = true;

        let ext = holds.extend(1_100, Some(&h.id), 1_800).unwrap();
        assert_eq!(ext.ends_unix, 1_000 + 3_600 + 1_800);
        assert!(!ext.pre_end_warned);

        // Extending by 20h caps cleanly at now + 12h.
        let capped = holds.extend(2_000, Some(&h.id), 20 * 3_600).unwrap();
        assert_eq!(capped.ends_unix, 2_000 + MAX_COMMAND_HOLD_SECS);
    }

    #[test]
    fn ending_an_already_ended_hold_is_not_an_error() {
        let mut holds = CommandHolds::new();
        let h = holds
            .start(1_000, Some(600), Some("task"), None, None, false)
            .unwrap();
        let first = holds.end(Some(&h.id), false);
        assert!(!first.already_ended);
        assert_eq!(first.ended.len(), 1);

        let second = holds.end(Some(&h.id), false);
        assert!(second.already_ended);
        assert!(second.ended.is_empty());

        let empty = holds.end(None, false);
        assert!(empty.already_ended);
    }

    #[test]
    fn end_without_id_prefers_non_connection_bound_holds() {
        let mut holds = CommandHolds::new();
        let run_hold = holds
            .start(1_000, Some(3_600), Some("npm test"), Some(42), Some(1), true)
            .unwrap();
        let manual_cli = holds
            .start(1_005, Some(3_600), Some("deploy"), None, None, false)
            .unwrap();

        let res = holds.end(None, false);
        assert!(!res.already_ended);
        assert_eq!(res.ended[0].id, manual_cli.id);
        assert_eq!(holds.len(), 1);
        assert!(holds.get(&run_hold.id).is_some());
    }

    #[test]
    fn prune_removes_expired_and_dead_pid_holds() {
        let mut holds = CommandHolds::new();
        let h_exp = holds
            .start(1_000, Some(60), Some("short"), None, None, false)
            .unwrap();
        let h_pid = holds
            .start(1_000, Some(3_600), Some("watched"), Some(555), Some(99), false)
            .unwrap();
        let h_keep = holds
            .start(1_000, Some(3_600), Some("alive"), Some(777), Some(88), false)
            .unwrap();

        let removed = holds.prune(1_060, |pid, birth| pid == 777 && birth == Some(88));
        let removed_ids: Vec<&str> = removed.iter().map(|h| h.id.as_str()).collect();
        assert!(removed_ids.contains(&h_exp.id.as_str()));
        assert!(removed_ids.contains(&h_pid.id.as_str()));
        assert_eq!(holds.len(), 1);
        assert!(holds.get(&h_keep.id).is_some());
    }

    #[test]
    fn current_process_reports_alive_and_bogus_pid_does_not() {
        let pid = std::process::id();
        let birth = query_process_alive_birth(pid).expect("current process must be alive");
        assert!(is_pid_alive(pid, Some(birth)));
        assert!(!is_pid_alive(0, None));
        assert!(!is_pid_alive(u32::MAX, None));
    }

    #[test]
    fn label_sanitization_collapses_whitespace_and_truncates() {
        assert_eq!(sanitize_label(Some("  npm\n  run   build  "), None), "npm run build");
        assert_eq!(sanitize_label(Some("   "), Some(123)), "PID 123");
        assert_eq!(sanitize_label(None, None), "Command hold");
        let long = "a".repeat(200);
        assert_eq!(sanitize_label(Some(&long), None).len(), MAX_LABEL_LEN);
    }
}
