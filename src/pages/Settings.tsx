/**
 * The surviving choices. Everything Ember decides on its own is narrated
 * here rather than offered as a toggle.
 */

import { type CSSProperties, useEffect, useRef, useState } from "react";
import { Check, ChevronDown, Volume2 } from "lucide-react";

import { Button, Segmented, Switch, type SegmentedOption } from "../components/ui";
import { api } from "../lib/api";
import { useReady, useStore } from "../lib/store";
import type { CliInstallStatus, SoundEvent, SoundPreset, Theme } from "../types";

const PREVIEW_SEQUENCE: { event: SoundEvent; label: string }[] = [
  { event: "agent_start", label: "start cue" },
  { event: "agent_finish", label: "finish cue" },
  { event: "pre_end_warning", label: "5-min warning cue" },
];

const SOUND_PRESETS: { value: SoundPreset; label: string; hint: string }[] = [
  { value: "calm", label: "Calm", hint: "Warm felt piano — soft and unhurried." },
  { value: "smooth", label: "Smooth", hint: "Velvet ambient swell — lush and gentle." },
  { value: "crystal", label: "Crystal", hint: "Delicate harp brush — light and sparkling." },
  { value: "minimal", label: "Minimal", hint: "Sudden wooden tap — dry and brief." },
  { value: "classic", label: "Classic", hint: "Original Ember chimes." },
  { value: "silent", label: "Silent", hint: "Notifications only, no sound." },
];

const THEMES = [
  { value: "system" as const, label: "System" },
  { value: "light" as const, label: "Light" },
  { value: "dark" as const, label: "Dark" },
];

const FLOOR_STEPS = ["10", "15", "20", "30"];

/** String-valued choices for the per cent floor; the active one is mirrored back. */
function floorOptionsFor(percent: number): SegmentedOption<string>[] {
  const options = FLOOR_STEPS.map((value) => ({ value, label: `${value}%` }));
  const value = String(percent);
  // A hand-edited settings file may hold an off-step value; show it as-is.
  if (!options.some((option) => option.value === value)) {
    options.push({ value, label: `${value}%` });
  }
  return options;
}

interface LogLine {
  t: string | null;
  m: string;
}

function parseLog(text: string): LogLine[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean)
    .slice(-8)
    .map((line) => {
      if (line.startsWith("[")) {
        const end = line.indexOf("]");
        if (end > 0) {
          return { t: line.slice(1, end), m: line.slice(end + 1).trim() };
        }
      }
      return { t: null, m: line };
    });
}

export function SettingsPage() {
  const { snapshot, settings } = useReady();
  const {
    apply,
    update,
    updateChecking,
    updateError,
    updateProgress,
    checkUpdate,
    installUpdate,
  } = useStore();
  const [log, setLog] = useState<LogLine[]>([]);
  const [diagnosticsOpen, setDiagnosticsOpen] = useState(false);
  const [version, setVersion] = useState<string | null>(null);
  const [cli, setCli] = useState<CliInstallStatus | null>(null);
  const [cliBusy, setCliBusy] = useState<"install" | "repair" | "remove" | null>(null);
  const [cliError, setCliError] = useState<string | null>(null);
  const [cliJustInstalled, setCliJustInstalled] = useState(false);
  const [presetMenuOpen, setPresetMenuOpen] = useState(false);
  const [presetMenuUp, setPresetMenuUp] = useState(false);
  const [draftVolume, setDraftVolume] = useState<number | null>(null);
  const [previewCueLabel, setPreviewCueLabel] = useState<string | null>(null);
  const [previewingPreset, setPreviewingPreset] = useState<SoundPreset | null>(null);
  const previewWaitRef = useRef<{ timer: number; cancel: () => void } | null>(null);
  const previewRunIdRef = useRef(0);
  const presetDropdownRef = useRef<HTMLDivElement | null>(null);
  const effectiveVolume = draftVolume ?? settings.notifications.volume;

  const stopPreviewSequence = () => {
    previewRunIdRef.current += 1;
    if (previewWaitRef.current !== null) {
      window.clearTimeout(previewWaitRef.current.timer);
      previewWaitRef.current.cancel();
      previewWaitRef.current = null;
    }
    setPreviewCueLabel(null);
    setPreviewingPreset(null);
  };

  const waitPreview = (ms: number) =>
    new Promise<void>((resolve) => {
      const timer = window.setTimeout(() => {
        previewWaitRef.current = null;
        resolve();
      }, ms);
      previewWaitRef.current = { timer, cancel: resolve };
    });

  const playPresetSequence = async (preset: SoundPreset, vol: number) => {
    if (previewingPreset === preset) {
      stopPreviewSequence();
      return;
    }
    stopPreviewSequence();
    const runId = previewRunIdRef.current;
    setPreviewingPreset(preset);

    for (let i = 0; i < PREVIEW_SEQUENCE.length; i += 1) {
      if (previewRunIdRef.current !== runId) return;
      const step = PREVIEW_SEQUENCE[i];
      setPreviewCueLabel(`Playing ${step.label}…`);
      let durationMs = 500;
      try {
        const playedMs = await api.previewSoundPreset(preset, step.event, vol);
        if (typeof playedMs === "number" && Number.isFinite(playedMs) && playedMs > 0) {
          durationMs = playedMs;
        }
      } catch {
        // Ignore transient preview errors and fall back to default pacing.
      }
      if (previewRunIdRef.current !== runId) return;
      const gapMs = i < PREVIEW_SEQUENCE.length - 1 ? 450 : 250;
      await waitPreview(durationMs + gapMs);
    }

    if (previewRunIdRef.current === runId) {
      setPreviewCueLabel(null);
      setPreviewingPreset(null);
    }
  };

  useEffect(() => {
    return () => {
      previewRunIdRef.current += 1;
      if (previewWaitRef.current !== null) {
        window.clearTimeout(previewWaitRef.current.timer);
        previewWaitRef.current.cancel();
        previewWaitRef.current = null;
      }
    };
  }, []);

  const commitVolume = (vol: number, preview: boolean) => {
    stopPreviewSequence();
    setDraftVolume(null);
    apply({
      notifications: {
        ...settings.notifications,
        volume: vol,
      },
    });
    if (
      preview &&
      settings.notifications.sounds_enabled &&
      settings.notifications.sound_preset !== "silent" &&
      vol > 0
    ) {
      void api.previewSoundPreset(
        settings.notifications.sound_preset,
        "agent_start",
        vol,
      );
    }
  };

  const togglePresetMenu = () => {
    setPresetMenuOpen((open) => {
      if (open) return false;
      const el = presetDropdownRef.current;
      if (el) {
        const rect = el.getBoundingClientRect();
        const container = el.closest(".content");
        const bottomEdge = container
          ? container.getBoundingClientRect().bottom
          : window.innerHeight;
        setPresetMenuUp(bottomEdge - rect.bottom < 320);
      } else {
        setPresetMenuUp(false);
      }
      return true;
    });
  };

  useEffect(() => {
    if (!presetMenuOpen) return;
    const onPointerDown = (event: MouseEvent) => {
      if (
        presetDropdownRef.current &&
        !presetDropdownRef.current.contains(event.target as Node)
      ) {
        setPresetMenuOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setPresetMenuOpen(false);
      }
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [presetMenuOpen]);

  const activePreset =
    SOUND_PRESETS.find((p) => p.value === settings.notifications.sound_preset) ??
    SOUND_PRESETS[0];

  useEffect(() => {
    void api
      .cliStatus()
      .then(setCli)
      .catch(() => {
        // Non-fatal if status check fails on first load.
      });
  }, []);

  const runCliInstall = async (mode: "install" | "repair") => {
    setCliBusy(mode);
    setCliError(null);
    try {
      const next = await api.cliInstall();
      setCli(next);
      setCliJustInstalled(true);
    } catch (err) {
      setCliError(err instanceof Error ? err.message : String(err));
    } finally {
      setCliBusy(null);
    }
  };

  const runCliRemove = async () => {
    setCliBusy("remove");
    setCliError(null);
    try {
      const next = await api.cliRemove();
      setCli(next);
      setCliJustInstalled(false);
    } catch (err) {
      setCliError(err instanceof Error ? err.message : String(err));
    } finally {
      setCliBusy(null);
    }
  };

  useEffect(() => {
    if (!diagnosticsOpen) return;
    let alive = true;
    const pull = () => {
      if (document.hidden) return;
      api
        .getRecentLog()
        .then((text) => {
          if (alive) setLog(parseLog(text));
        })
        .catch(() => {
          // The log is a convenience; never let it break the screen.
        });
    };
    pull();
    const timer = window.setInterval(pull, 5000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [diagnosticsOpen]);

  useEffect(() => {
    void api
      .appVersion()
      .then(setVersion)
      .catch(() => {
        // The version line is cosmetic; never let it break the screen.
      });
  }, []);

  const updateHint = updateError
    ? updateError
    : update
      ? `Version ${update.version} is ready to install. Ember restarts to finish.`
      : updateChecking
        ? "Checking GitHub for a newer release…"
        : "You're on the latest version. Ember checks GitHub on its own every few hours.";

  return (
    <div className="page page--settings">
      <header className="pagehead col">
        <h1 className="h1" data-rise style={{ "--i": 0 } as CSSProperties}>
          Settings
        </h1>
        <p className="sub" data-rise style={{ "--i": 1 } as CSSProperties}>
          Preferences for your everyday workflow.
        </p>
      </header>

      <section className="section wide settings-group">
        <h2 className="h2">General</h2>
        <div className="rows">
          <div className="srow" data-rise style={{ "--i": 0 } as CSSProperties}>
            <div>
              <div className="srow__label">Launch at login</div>
              <div className="srow__hint">Start Ember when you sign in to Windows.</div>
            </div>
            <Switch
              label="Launch at login"
              checked={settings.launch_at_login}
              onChange={(next) => apply({ launch_at_login: next })}
            />
          </div>
          <div className="srow" data-rise style={{ "--i": 1 } as CSSProperties}>
            <div>
              <div className="srow__label">Appearance</div>
              <div className="srow__hint">Follow Windows, or hold it light or dark.</div>
            </div>
            <Segmented
              label="Appearance"
              value={settings.theme}
              options={THEMES}
              onChange={(theme: Theme) => apply({ theme })}
            />
          </div>
        </div>
      </section>

      <section className="section wide settings-group">
        <h2 className="h2">Notifications &amp; sounds</h2>
        <div className="rows">
          <div className="srow" data-rise style={{ "--i": 0 } as CSSProperties}>
            <div>
              <div className="srow__label">Notifications</div>
              <div className="srow__hint">
                Windows toasts when agents or command holds start, warn before ending, or finish.
              </div>
            </div>
            <Switch
              label="Notifications"
              checked={settings.notifications.toasts_enabled}
              onChange={(next) =>
                apply({
                  notifications: {
                    ...settings.notifications,
                    toasts_enabled: next,
                    mute: !next && !settings.notifications.sounds_enabled,
                  },
                })
              }
            />
          </div>
          <div className="srow" data-rise style={{ "--i": 1 } as CSSProperties}>
            <div>
              <div className="srow__label">Sounds</div>
              <div className="srow__hint">
                Synthesised cues so you can tell agents, command holds, and warnings apart by ear.
              </div>
            </div>
            <Switch
              label="Sounds"
              checked={settings.notifications.sounds_enabled}
              onChange={(next) => {
                if (!next) stopPreviewSequence();
                apply({
                  notifications: {
                    ...settings.notifications,
                    sounds_enabled: next,
                    mute: !next && !settings.notifications.toasts_enabled,
                  },
                });
              }}
            />
          </div>
          <div className="srow" data-rise style={{ "--i": 2 } as CSSProperties}>
            <div>
              <div className="srow__label">Sound preset</div>
              <div className="srow__hint">{previewCueLabel ?? activePreset.hint}</div>
            </div>
            <div className="preset-controls" ref={presetDropdownRef}>
              {activePreset.value !== "silent" && (
                <button
                  type="button"
                  className={`preset-preview-btn${previewingPreset === activePreset.value ? " is-playing" : ""}`}
                  disabled={!settings.notifications.sounds_enabled}
                  title={
                    previewingPreset === activePreset.value
                      ? "Stop preview"
                      : `Preview ${activePreset.label} (plays start, finish, and warning cues)`
                  }
                  aria-label={`Preview ${activePreset.label}`}
                  onClick={() => void playPresetSequence(activePreset.value, effectiveVolume)}
                >
                  <Volume2 size={16} aria-hidden="true" />
                </button>
              )}
              <button
                type="button"
                className={`preset-trigger${presetMenuOpen ? " is-open" : ""}`}
                aria-haspopup="listbox"
                aria-expanded={presetMenuOpen}
                aria-label="Sound preset"
                disabled={!settings.notifications.sounds_enabled}
                onClick={togglePresetMenu}
              >
                <span className="preset-trigger__label">{activePreset.label}</span>
                <ChevronDown size={14} className="preset-trigger__chevron" aria-hidden="true" />
              </button>
              {presetMenuOpen && (
                <div
                  className={`preset-menu${presetMenuUp ? " preset-menu--up" : ""}`}
                  role="listbox"
                  aria-label="Sound preset options"
                >
                  {SOUND_PRESETS.map((preset) => {
                    const active = settings.notifications.sound_preset === preset.value;
                    return (
                      <div
                        key={preset.value}
                        className={`preset-option${active ? " is-active" : ""}`}
                      >
                        <button
                          type="button"
                          role="option"
                          aria-selected={active}
                          className="preset-option__select"
                          onClick={() => {
                            stopPreviewSequence();
                            apply({
                              notifications: {
                                ...settings.notifications,
                                sound_preset: preset.value,
                              },
                            });
                            setPresetMenuOpen(false);
                          }}
                        >
                          <span className="preset-option__check" aria-hidden="true">
                            {active && <Check size={13} />}
                          </span>
                          <span className="preset-option__copy">
                            <span className="preset-option__name">{preset.label}</span>
                            <span className="preset-option__hint">{preset.hint}</span>
                          </span>
                        </button>
                        {preset.value !== "silent" && (
                          <button
                            type="button"
                            className={`preset-option__preview${previewingPreset === preset.value ? " is-playing" : ""}`}
                            title={
                              previewingPreset === preset.value
                                ? "Stop preview"
                                : `Preview ${preset.label} (plays start, finish, and warning cues)`
                            }
                            aria-label={`Preview ${preset.label}`}
                            onClick={(e) => {
                              e.stopPropagation();
                              void playPresetSequence(preset.value, effectiveVolume);
                            }}
                          >
                            <Volume2 size={13} aria-hidden="true" />
                          </button>
                        )}
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          </div>
          <div className="srow" data-rise style={{ "--i": 3 } as CSSProperties}>
            <div>
              <div className="srow__label">Volume</div>
              <div className="srow__hint">
                Adjust loudness across all presets.
              </div>
            </div>
            <div className="volume-control">
              <input
                type="range"
                min={0}
                max={100}
                step={1}
                aria-label="Sound volume"
                className="volume-slider"
                style={{
                  "--vol-pct": `${Math.round(effectiveVolume * 100)}%`,
                } as CSSProperties}
                disabled={
                  !settings.notifications.sounds_enabled ||
                  settings.notifications.sound_preset === "silent"
                }
                value={Math.round(effectiveVolume * 100)}
                onChange={(e) => {
                  setDraftVolume(Number(e.target.value) / 100);
                }}
                onPointerUp={(e) => {
                  commitVolume(Number(e.currentTarget.value) / 100, true);
                }}
                onKeyUp={(e) => {
                  if (
                    e.key === "ArrowLeft" ||
                    e.key === "ArrowRight" ||
                    e.key === "ArrowUp" ||
                    e.key === "ArrowDown" ||
                    e.key === "Home" ||
                    e.key === "End"
                  ) {
                    commitVolume(Number(e.currentTarget.value) / 100, true);
                  }
                }}
                onBlur={(e) => {
                  if (draftVolume !== null) {
                    commitVolume(Number(e.currentTarget.value) / 100, false);
                  }
                }}
              />
              <span className="volume-value">
                {Math.round(effectiveVolume * 100)}%
              </span>
            </div>
          </div>
        </div>
      </section>
      <section className="section wide settings-group">
        <h2 className="h2">Power &amp; display</h2>
        <div className="rows">
          <div className="srow srow--battery-floor" data-rise style={{ "--i": 3 } as CSSProperties}>
            <div>
              <div className="srow__label">Battery floor</div>
              <div className="srow__hint">
                Release the hold below this level.
              </div>
            </div>
            <Segmented
              label="Battery floor"
              value={String(settings.battery_floor_percent)}
              options={floorOptionsFor(settings.battery_floor_percent)}
              onChange={(value: string) => apply({ battery_floor_percent: Number(value) })}
            />
          </div>
          <div className="srow" data-rise style={{ "--i": 4 } as CSSProperties}>
            <div>
              <div className="srow__label">Require charger for lid hold</div>
              <div className="srow__hint">
                Only override the lid-close action while plugged in.
              </div>
            </div>
            <Switch
              label="Require charger for lid hold"
              checked={settings.require_charger_for_lid}
              onChange={(next) => apply({ require_charger_for_lid: next })}
            />
          </div>
          <div className="srow" data-rise style={{ "--i": 5 } as CSSProperties}>
            <div>
              <div className="srow__label">Keep the screen on</div>
              <div className="srow__hint">
                Keep the display lit during agent holds. Manual holds always keep it lit.
              </div>
            </div>
            <Switch
              label="Keep the screen on"
              checked={settings.keep_display_on}
              onChange={(next) => apply({ keep_display_on: next })}
            />
          </div>
        </div>
        <div className="safety-note">Battery Saver always takes priority. Closed-lid holds are limited to {snapshot.lid.cap_hours} hours.</div>
        {snapshot.capabilities.modern_standby && (
          <div className="safety-note">Windows limits battery-powered holds on this Modern Standby device. Plug in for extended runs.</div>
        )}
      </section>

      <section className="section wide settings-group">
        <h2 className="h2">Command line</h2>
        <div className="rows">
          <div className="srow" data-rise style={{ "--i": 0 } as CSSProperties}>
            <div>
              <div className="srow__label">
                ember CLI
                {cli?.installed && !cli.needs_repair
                  ? ` · Installed v${cli.installed_version ?? cli.bundled_version}`
                  : cli?.needs_repair
                    ? " · Needs repair"
                    : ""}
              </div>
              <div className="srow__hint">
                {cliBusy === "install"
                  ? "Installing ember to your user PATH…"
                  : cliBusy === "repair"
                    ? "Repairing ember CLI and refreshing your user PATH…"
                    : cliBusy === "remove"
                      ? "Removing ember CLI and cleaning up your user PATH…"
                      : cliError
                        ? cliError
                        : cliJustInstalled && cli?.installed
                          ? `Installed v${cli.installed_version ?? cli.bundled_version}. Open a new terminal window to use ember.`
                          : (cli?.detail ??
                            "Install the ember command for coding agents and scripts (per-user, no admin rights).")}
              </div>
            </div>
            <div className="srow__actions">
              {!cli || (!cli.installed && !cli.needs_repair) ? (
                <Button
                  variant="primary"
                  disabled={cliBusy !== null || (cli !== null && !cli.source_available)}
                  onClick={() => void runCliInstall("install")}
                >
                  {cliBusy === "install" ? "Installing…" : "Install"}
                </Button>
              ) : (
                <>
                  {cli.needs_repair && (
                    <Button
                      variant="primary"
                      disabled={cliBusy !== null || !cli.source_available}
                      onClick={() => void runCliInstall("repair")}
                    >
                      {cliBusy === "repair" ? "Repairing…" : "Repair"}
                    </Button>
                  )}
                  <Button
                    variant="ghost"
                    disabled={cliBusy !== null}
                    onClick={() => void runCliRemove()}
                  >
                    {cliBusy === "remove" ? "Removing…" : "Remove"}
                  </Button>
                </>
              )}
            </div>
          </div>
        </div>
      </section>

      <section className="section settings-updates" data-reveal>
        <h2 className="h2">Updates</h2>
        <p className="meta">
          Ember updates from GitHub. Every download is signature-verified before it runs.
        </p>
        <div className="rows">
          <div className="srow" data-rise style={{ "--i": 0 } as CSSProperties}>
            <div>
              <div className="srow__label">Ember{version ? ` v${version}` : ""}</div>
              <div className="srow__hint">{updateHint}</div>
            </div>
            {update ? (
              <Button
                variant="primary"
                onClick={() => void installUpdate()}
                disabled={updateProgress !== null}
              >
                {updateProgress !== null
                  ? `Installing ${updateProgress}%`
                  : `Install v${update.version}`}
              </Button>
            ) : (
              <Button variant="quiet" onClick={() => void checkUpdate()} disabled={updateChecking}>
                {updateChecking ? "Checking…" : "Check now"}
              </Button>
            )}
          </div>
        </div>
      </section>

      <details
        className="section diagnostics"
        onToggle={(e) => setDiagnosticsOpen(e.currentTarget.open)}
      >
        <summary>Recent activity</summary>
        <p className="meta">The last decisions from the engine, oldest first.</p>
        {log.length > 0 ? (
          <div className="log">
            {log.map((line, index) => (
              <div
                className="log__line"
                key={index}
                data-rise
                style={{ "--i": index } as CSSProperties}
              >
                {line.t && <span className="log__t">{line.t}</span>}
                <span className="log__m">{line.m}</span>
              </div>
            ))}
          </div>
        ) : (
          <p className="empty-line">Nothing has happened yet.</p>
        )}
      </details>
    </div>
  );
}
