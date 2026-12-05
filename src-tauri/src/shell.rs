//! The window shell: sizing, the 250 ms state loop, the overlay icon, backdrop
//! and notifications.
//!
//! Everything that needs the Win32 main thread lives here and is driven from a
//! single background loop, so the Tauri commands stay pure state mutations.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, WebviewWindow,
    image::Image,
};
use tauri_plugin_autostart::ManagerExt;

use crate::Ember;
use crate::agents::AgentId;
use crate::backdrop;
use crate::engine::{FinishSource, Notify};
use crate::settings::{Notifications, Settings, Theme};
use crate::sound::{self, SoundEvent};

/// The single window's label, shared by every lookup.
pub const MAIN_WINDOW: &str = "main";

/// The state loop's period. The engine throttles snapshots to 1/s itself.
const LOOP_INTERVAL: Duration = Duration::from_millis(250);

/// Ember's default window size, in logical pixels. Opens centered inside the
/// monitor work area (e.g. 1432x894 at 125% DPI on 1080p) with balanced
/// breathing room below the top edge and well clear of the Windows taskbar.
pub const DEFAULT_WIDTH: u32 = 1146;
pub const DEFAULT_HEIGHT: u32 = 715;

/// Ignore maximization transition frames when remembering normal geometry.
pub fn oversized_restore(width: u32, height: u32, monitor_width: u32, monitor_height: u32) -> bool {
    monitor_width > 0
        && monitor_height > 0
        && width >= monitor_width * 94 / 100
        && height >= monitor_height * 90 / 100
}

/// Restore size, position and (when `allow_maximize` is true) maximised state,
/// clamping onto a real monitor. `allow_maximize` must be false for `--background`
/// launches because Win32 `SW_SHOWMAXIMIZED` reveals a hidden window.
pub fn place_window(window: &WebviewWindow, settings: &Settings, allow_maximize: bool) {
    let ws = &settings.window;
    if window.is_minimized().unwrap_or(false) || window.is_maximized().unwrap_or(false) {
        return;
    }
    let scale = window.scale_factor().unwrap_or(1.0);
    if let Some(work) = work_area(window, ws.x.zip(ws.y)) {
        let saved = if ws.placed && !oversized_restore(ws.width, ws.height, work.2, work.3) {
            ws.x.zip(ws.y).map(|(x, y)| (x, y, ws.width, ws.height))
        } else {
            None
        };
        let (x, y, w, h) = fit_to_work_area(saved, work, scale);
        let _ = window.set_size(PhysicalSize::new(w, h));
        let _ = window.set_position(PhysicalPosition::new(x, y));
        // If moving onto the target monitor changed DPI scaling, re-fit once so
        // WM_DPICHANGED cannot grow the window past the taskbar work area.
        let new_scale = window.scale_factor().unwrap_or(scale);
        if (new_scale - scale).abs() > 0.01
            && let Some(new_work) = work_area(window, Some((x, y)))
        {
            let (nx, ny, nw, nh) = fit_to_work_area(saved, new_work, new_scale);
            let _ = window.set_size(PhysicalSize::new(nw, nh));
            let _ = window.set_position(PhysicalPosition::new(nx, ny));
        }
    } else {
        let _ = window.set_size(LogicalSize::new(
            f64::from(DEFAULT_WIDTH),
            f64::from(DEFAULT_HEIGHT),
        ));
        let _ = window.center();
    }
    if allow_maximize && ws.maximized {
        let _ = window.maximize();
    }
}

fn work_area(window: &WebviewWindow, saved: Option<(i32, i32)>) -> Option<(i32, i32, u32, u32)> {
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    };
    let handle = window.hwnd().ok()?;
    let monitor = unsafe {
        match saved {
            Some((x, y)) => MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromWindow(HWND(handle.0 as _), MONITOR_DEFAULTTONEAREST),
        }
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let r = info.rcWork;
        Some((
            r.left,
            r.top,
            (r.right - r.left) as u32,
            (r.bottom - r.top) as u32,
        ))
    } else {
        None
    }
}

/// All values are physical pixels. Respect the taskbar on any monitor and DPI.
pub fn fit_to_work_area(
    saved: Option<(i32, i32, u32, u32)>,
    work: (i32, i32, u32, u32),
    scale: f64,
) -> (i32, i32, u32, u32) {
    let (left, top, ww, wh) = work;
    let h_margin = ((24.0 * scale).round() as u32).min(ww / 4);
    // Keep generous, symmetric vertical clearance (~50 logical px; ~63px at
    // 125% DPI) below the top edge and above the Windows taskbar on every DPI.
    let v_margin = ((50.0 * scale).round() as u32).min(wh / 4);
    let max_w = ww.saturating_sub(2 * h_margin).max(1);
    let max_h = wh.saturating_sub(2 * v_margin).max(1);
    let (w, h) = match saved {
        Some((_, _, w, h)) => (w.min(max_w).max(1), h.min(max_h).max(1)),
        None => {
            let w = ((f64::from(DEFAULT_WIDTH) * scale).round() as u32)
                .min(max_w)
                .max(1);
            let h = ((f64::from(DEFAULT_HEIGHT) * scale).round() as u32)
                .min(max_h)
                .max(1);
            (w, h)
        }
    };
    let (x, y) = saved.map(|(x, y, _, _)| (x, y)).unwrap_or((
        left + ((ww - w) / 2) as i32,
        top + ((wh - h) / 2) as i32,
    ));
    let max_x = left + ww.saturating_sub(w + h_margin) as i32;
    let max_y = top + wh.saturating_sub(h + v_margin) as i32;
    (
        x.clamp(left + h_margin as i32, max_x.max(left + h_margin as i32)),
        y.clamp(top + v_margin as i32, max_y.max(top + v_margin as i32)),
        w,
        h,
    )
}

/// Bring the window to the foreground robustly. `show`/`unminimize`/`set_focus`
/// alone are not enough in practice: a window that is shown right after startup
/// (or during the single-instance handoff) often never actually reaches the
/// foreground. Flipping always-on-top on and off again forces Windows to raise
/// it, and `SetForegroundWindow` finishes the job.
pub fn force_show(window: &WebviewWindow) {
    let was_hidden = !window.is_visible().unwrap_or(true);
    let _ = window.show();
    let _ = window.unminimize();
    // If Ember launched silently in `--background` while the user's saved
    // window state was maximized, restore the maximized state on first reveal.
    if was_hidden
        && let Some(state) = window.app_handle().try_state::<Ember>()
        && let Ok(engine) = state.engine.lock()
        && engine.settings.window.maximized
    {
        let _ = window.maximize();
    }
    let _ = window.set_always_on_top(true);
    let _ = window.set_focus();
    if let Ok(handle) = window.hwnd() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
        let hwnd = HWND(handle.0 as isize as *mut core::ffi::c_void);
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }
    let _ = window.set_always_on_top(false);
}

/// Physical rectangles of every monitor, as `(x, y, width, height)`.
pub fn monitor_rects(window: &WebviewWindow) -> Vec<(i32, i32, u32, u32)> {
    window
        .available_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            let p = m.position();
            let s = m.size();
            (p.x, p.y, s.width, s.height)
        })
        .collect()
}

/// Keep the window on a real monitor, and centre it if the saved spot is gone.
pub fn clamp_rect(x: i32, y: i32, w: u32, h: u32, monitors: &[(i32, i32, u32, u32)]) -> (i32, i32) {
    if monitors.is_empty() {
        return (x, y);
    }
    let wi = w as i32;
    let hi = h as i32;
    let visible = monitors.iter().any(|(mx, my, mw, mh)| {
        let overlap_x = (x + wi).min(mx + *mw as i32) - x.max(*mx);
        let overlap_y = (y + hi).min(my + *mh as i32) - y.max(*my);
        // At least a usable corner (120x60 px) has to be on screen.
        overlap_x >= 120 && overlap_y >= 60
    });
    if visible {
        return (x, y);
    }
    let (mx, my, mw, mh) = monitors[0];
    (
        mx + ((mw as i32 - wi) / 2).max(0),
        my + ((mh as i32 - hi) / 2).max(0),
    )
}

/// Record the live geometry so the next launch restores it.
pub fn remember_window(window: &WebviewWindow, ember: &Ember) {
    if !window.is_visible().unwrap_or(false) {
        return;
    }
    let Ok(position) = window.outer_position() else {
        return;
    };
    let Ok(size) = window.inner_size() else {
        return;
    };
    let maximized = window.is_maximized().unwrap_or(false);
    let minimized = window.is_minimized().unwrap_or(false);
    if minimized {
        return;
    }

    let Ok(mut engine) = ember.engine.lock() else {
        return;
    };
    let ws = &mut engine.settings.window;
    let fullscreen_frame = window.current_monitor().ok().flatten().is_some_and(|m| {
        oversized_restore(size.width, size.height, m.size().width, m.size().height)
    });
    if !maximized && !fullscreen_frame {
        ws.x = Some(position.x);
        ws.y = Some(position.y);
        ws.width = size.width.max(760);
        ws.height = size.height.max(520);
    }
    ws.maximized = maximized;
    ws.placed = true;
    drop(engine);
    ember.window_dirty.store(true, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

/// The sound event, toast title, and toast body a transition maps to.
pub fn notify_parts(notify: &Notify) -> (SoundEvent, String, String) {
    match notify {
        Notify::AgentStarted { label } => (
            SoundEvent::AgentStart,
            "Ember".to_string(),
            format!("{label} started working. Holding the PC awake."),
        ),
        Notify::AgentFinished { label } => (
            SoundEvent::AgentFinish,
            "Ember".to_string(),
            format!("{label} finished."),
        ),
        Notify::CommandStarted { label, until_text } => (
            SoundEvent::CommandStart,
            "Ember".to_string(),
            format!("Command hold started: {label}, until {until_text}"),
        ),
        Notify::CommandFinished { .. } => (
            SoundEvent::CommandEnd,
            "Ember".to_string(),
            "Command hold ended.".to_string(),
        ),
        Notify::PreEndWarning { label, mins_left } => {
            let unit = if *mins_left == 1 { "minute" } else { "minutes" };
            (
                SoundEvent::PreEndWarning,
                "Hold ending soon".to_string(),
                format!("{label} ends in about {mins_left} {unit}."),
            )
        }
        Notify::AllFinished { source, label } => {
            let event = match source {
                FinishSource::Command => SoundEvent::CommandEnd,
                _ => SoundEvent::AgentFinish,
            };
            let title = match (source, label.as_deref()) {
                (FinishSource::Agent, Some(name)) => format!("{name} finished"),
                (FinishSource::Command, _) => "Command hold ended".to_string(),
                _ => "Ember".to_string(),
            };
            (
                event,
                title,
                "Everything finished. The PC can sleep again.".to_string(),
            )
        }
        Notify::Battery => (
            SoundEvent::BatteryLow,
            "Battery guardrail".to_string(),
            "Ember released the hold because the battery rules said so.".to_string(),
        ),
    }
}

/// Fire the sound and/or toast for a transition according to the user's
/// separate Sounds and Notifications switches.
pub fn fire(app: &AppHandle, notifications: &Notifications, notify: &Notify) {
    let (event, title, body) = notify_parts(notify);
    if notifications.sounds_active() {
        sound::play_event(notifications.sound_preset, event, notifications.volume);
    }
    if notifications.toasts_active() {
        toast(app, &title, &body);
    }
}

/// Preview a sound + toast from Settings.
pub fn preview(
    app: &AppHandle,
    notifications: &Notifications,
    notify: &Notify,
) -> Result<(), String> {
    if !notifications.sounds_active() && !notifications.toasts_active() {
        return Err("Sounds and notifications are both off".to_string());
    }
    fire(app, notifications, notify);
    Ok(())
}

/// A best-effort Windows toast. Never allowed to break the app.
pub fn toast(app: &AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    let _ = app.notification().builder().title(title).body(body).show();
}

/// Convenience used by commands that want a plain toast.
pub fn show_notification(app: &AppHandle, notifications: &Notifications, title: &str, body: &str) {
    if !notifications.toasts_active() {
        return;
    }
    toast(app, title, body);
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

/// Start the state loop. One loop drives the engine, the window's title,
/// overlay icon, theme and backdrop, so there is exactly one source of truth.
pub fn spawn_loop(app: AppHandle, window: WebviewWindow) {
    let _ = std::thread::Builder::new()
        .name("ember-loop".into())
        .spawn(move || {
            let ember = app.state::<Ember>();

            let mut last_title = String::new();
            let mut last_overlay: Option<bool> = None;
            let mut last_theme: Option<Theme> = None;
            let mut last_autostart: Option<bool> = None;
            let mut was_visible = false;
            let mut last_saved = Instant::now();

            loop {
                let (outcome, settings) = {
                    let mut engine = match ember.engine.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let outcome = engine.tick(Instant::now());
                    (outcome, engine.settings.clone())
                };

                // --- window theme ----------------------------------------------
                if last_theme != Some(settings.theme) {
                    let theme = match settings.theme {
                        Theme::System => None,
                        Theme::Light => Some(tauri::Theme::Light),
                        Theme::Dark => Some(tauri::Theme::Dark),
                    };
                    let _ = window.set_theme(theme);
                    last_theme = Some(settings.theme);
                }

                // --- launch at login ------------------------------------------
                // Always refresh the Run entry once on startup when enabled so
                // upgrades from older versions pick up `--background` for quiet
                // tray starts at login.
                if last_autostart != Some(settings.launch_at_login) {
                    let autolaunch = app.autolaunch();
                    let current = autolaunch.is_enabled().unwrap_or(false);
                    let needs_sync = current != settings.launch_at_login
                        || (last_autostart.is_none() && settings.launch_at_login);
                    if needs_sync {
                        let result = if settings.launch_at_login {
                            autolaunch.enable()
                        } else {
                            autolaunch.disable()
                        };
                        if let Err(e) = result {
                            eprintln!("ember: could not update the launch-at-login entry: {e}");
                        }
                    }
                    last_autostart = Some(settings.launch_at_login);
                }

                let visible = window.is_visible().unwrap_or(false);

                // --- title ----------------------------------------------------
                if visible {
                    let title = outcome.snapshot.window_title();
                    if title != last_title {
                        let _ = window.set_title(&title);
                        last_title = title;
                    }
                }

                // --- tray -----------------------------------------------------
                // Cheap and idempotent; it only touches the items that changed.
                crate::tray::refresh(&app, &outcome.snapshot);

                // --- overlay icon ----------------------------------------------
                if visible && last_overlay != Some(outcome.snapshot.engaged) {
                    let icon = if outcome.snapshot.engaged {
                        Some(Image::new(&backdrop::ember_dot_rgba(), 16, 16).to_owned())
                    } else {
                        None
                    };
                    if window.set_overlay_icon(icon).is_ok() {
                        last_overlay = Some(outcome.snapshot.engaged);
                    }
                }

                // --- notifications & sounds ----------------------------------
                if settings.notifications.toasts_active() {
                    for notify in &outcome.toasts {
                        let (_, title, body) = notify_parts(notify);
                        toast(&app, &title, &body);
                    }
                }
                if settings.notifications.sounds_active() {
                    let preset = settings.notifications.sound_preset;
                    let volume = settings.notifications.volume;
                    for notify in &outcome.notifications {
                        let (event, _, _) = notify_parts(notify);
                        sound::play_event(preset, event, volume);
                    }
                }

                // --- emit ------------------------------------------------------
                // Avoid waking WebView2 and re-rendering React while hidden in
                // the tray; push an immediate snapshot the moment the window
                // becomes visible again.
                if visible && (outcome.emit || !was_visible) {
                    let _ = app.emit("state-changed", &outcome.snapshot);
                }
                was_visible = visible;

                // --- periodic settings save ------------------------------------
                if ember.window_dirty.load(Ordering::Relaxed)
                    && last_saved.elapsed() >= Duration::from_secs(5)
                {
                    ember.window_dirty.store(false, Ordering::Relaxed);
                    last_saved = Instant::now();
                    if let Ok(engine) = ember.engine.lock() {
                        let _ = engine.settings.save();
                    }
                }

                std::thread::sleep(LOOP_INTERVAL);
            }
        });
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Should closing the window be intercepted? Only while Ember is actually
/// holding the machine awake or a manual session is running.
pub fn should_confirm_close(ember: &Ember) -> bool {
    if ember.closing.load(Ordering::Relaxed) {
        return false;
    }
    let Ok(engine) = ember.engine.lock() else {
        return false;
    };
    engine.manual.active || engine.command_holds.is_active() || engine.sleep_blocker().is_engaged()
}

/// Agent ids in a stable, display-ready order.
pub fn agent_order() -> Vec<&'static str> {
    AgentId::ALL.iter().map(|a| a.id()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: (i32, i32, u32, u32) = (0, 0, 1920, 1080);
    const TWO: (i32, i32, u32, u32) = (1920, 0, 2560, 1440);

    #[test]
    fn default_and_saved_rects_stay_clear_of_the_taskbar() {
        // 1920x1080 at 125% DPI (work area 1920x1020): opens centered at
        // 1432x894 with ~63px top margin and ~63px clearance above the taskbar.
        let fresh = fit_to_work_area(None, (0, 0, 1920, 1020), 1.25);
        assert_eq!((fresh.2, fresh.3), (1433, 894));
        assert!(fresh.1 >= 63);
        assert!(fresh.1 + fresh.3 as i32 <= 957);
        // 1920x1080 laptop at 150% DPI (work area 1920x1008): stays well clear
        // of both top edge and taskbar (~75px each side).
        let hidpi = fit_to_work_area(None, (0, 0, 1920, 1008), 1.5);
        assert!(hidpi.1 >= 75);
        assert!(hidpi.1 + hidpi.3 as i32 <= 933);
        // 1366x768 laptop at 100% DPI (work area 1366x728).
        let laptop = fit_to_work_area(None, (0, 0, 1366, 728), 1.0);
        assert!(laptop.1 >= 50);
        assert!(laptop.1 + laptop.3 as i32 <= 678);
        let saved = fit_to_work_area(Some((270, 65, 1380, 889)), (0, 0, 1920, 1020), 1.25);
        assert_eq!(saved, (270, 65, 1380, 889));
        let small = fit_to_work_area(Some((-2000, 500, 1540, 970)), (-1280, 0, 1280, 720), 1.0);
        assert!(
            small.0 >= -1256
                && small.1 >= 50
                && small.0 + small.2 as i32 <= -24
                && small.1 + small.3 as i32 <= 670
        );
    }

    #[test]
    fn maximized_transition_dimensions_are_not_a_normal_window_size() {
        assert!(oversized_restore(1920, 1057, 1920, 1080));
        assert!(!oversized_restore(1075, 775, 1920, 1080));
        assert!(!oversized_restore(860, 620, 1920, 1080));
    }

    #[test]
    fn an_on_screen_position_is_left_alone() {
        assert_eq!(clamp_rect(200, 120, 1000, 720, &[ONE, TWO]), (200, 120));
        assert_eq!(clamp_rect(2100, 200, 1000, 720, &[ONE, TWO]), (2100, 200));
    }

    #[test]
    fn an_off_screen_window_is_centred_on_the_primary_monitor() {
        // Way off to the right, where no monitor exists.
        assert_eq!(clamp_rect(9000, 20, 1000, 720, &[ONE, TWO]), (460, 180));
        // Negative space with no monitor there.
        assert_eq!(clamp_rect(-5000, -4000, 1000, 720, &[ONE]), (460, 180));
    }

    #[test]
    fn a_monitor_that_vanished_still_lands_somewhere_visible() {
        // Saved on the second monitor, now unplugged.
        assert_eq!(clamp_rect(3000, 400, 1000, 720, &[ONE]), (460, 180));
    }

    #[test]
    fn a_sliver_of_overlap_is_not_enough() {
        // Only 40px of the window is on screen horizontally.
        assert_eq!(clamp_rect(1880, 100, 1000, 720, &[ONE]), (460, 180));
        // 200px across is plenty.
        assert_eq!(clamp_rect(1720, 100, 1000, 720, &[ONE]), (1720, 100));
    }

    #[test]
    fn no_monitors_means_no_clamping() {
        assert_eq!(clamp_rect(123, 456, 1000, 720, &[]), (123, 456));
    }

    #[test]
    fn defaults_are_the_documented_window_size() {
        assert_eq!((DEFAULT_WIDTH, DEFAULT_HEIGHT), (1146, 715));
    }

    #[test]
    fn agent_order_covers_every_agent() {
        let order = agent_order();
        assert_eq!(order.len(), AgentId::ALL.len());
        assert!(order.contains(&"claude-code"));
        assert!(order.contains(&"cline"));
    }

    #[test]
    fn notification_copy_matches_each_source() {
        let (c1, _, b1) = notify_parts(&Notify::AgentStarted {
            label: "Claude Code".into(),
        });
        assert_eq!(b1, "Claude Code started working. Holding the PC awake.");

        let (c2, _, b2) = notify_parts(&Notify::AgentFinished {
            label: "Claude Code".into(),
        });
        assert_eq!(b2, "Claude Code finished.");

        let (c3, _, b3) = notify_parts(&Notify::CommandStarted {
            label: "npm run build".into(),
            until_text: "16:30".into(),
        });
        assert_eq!(b3, "Command hold started: npm run build, until 16:30");

        let (c4, _, b4) = notify_parts(&Notify::CommandFinished {
            label: "npm run build".into(),
        });
        assert_eq!(b4, "Command hold ended.");

        let (_, _, b5) = notify_parts(&Notify::AllFinished {
            source: FinishSource::Mixed,
            label: None,
        });
        assert_eq!(b5, "Everything finished. The PC can sleep again.");

        // Distinct chimes for agent vs command start and end.
        assert_ne!(c1, c3);
        assert_ne!(c2, c4);
    }
}
