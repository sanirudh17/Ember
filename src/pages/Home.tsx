/**
 * The instrument. One state line (the largest thing in the window), the
 * controls a person actually touches, the live readings, and what is working
 * right now. Everything else Ember decides on its own.
 */

import { useState } from "react";
import { Laptop, Radar, Terminal } from "lucide-react";

import { InterfaceIcon } from "../components/InterfaceIcon";
import { AgentIcon } from "../components/AgentIcon";
import { CustomHoldDialog } from "../components/CustomHoldDialog";
import { Button, Switch } from "../components/ui";
import { api } from "../lib/api";
import { duration, plural } from "../lib/format";
import { useReady, useStore } from "../lib/store";
import { useAction } from "../lib/useAction";
import type { Snapshot } from "../types";

interface StateCopy {
  key: string;
  lines: string[];
  sub: string;
}

/**
 * The one authored line per state. It changes rarely, so the masked reveal
 * replays exactly when the truth changes.
 */
function stateCopy(s: Snapshot): StateCopy {
  if (s.paused) {
    return {
      key: "paused",
      lines: ["Paused."],
      sub: s.paused_countdown
        ? `Ember resumes in ${s.paused_countdown}.`
        : "Ember is not holding this PC awake right now.",
    };
  }
  if (s.blocker === "battery_low") {
    return {
      key: "blocked-battery",
      lines: ["Waiting", "for power."],
      sub: s.manual.active
        ? `Manual hold is paused below ${s.settings.battery_floor_percent}% battery. Plug in to resume it.`
        : (s.blocker_detail ??
          "The battery is low, so Ember let go to protect your session."),
    };
  }
  if (s.blocker === "battery_saver") {
    return {
      key: "blocked-saver",
      lines: ["Battery saver", "is on."],
      sub: s.manual.active
        ? "Manual hold is paused while Windows battery saver is on. It will resume automatically when battery saver turns off."
        : (s.blocker_detail ??
          "Windows battery saver is active, so Ember released the hold."),
    };
  }
  if (s.blocker === "lid_cap") {
    return {
      key: "blocked-cap",
      lines: ["Safety cap", "reached."],
      sub:
        s.blocker_detail ??
        "Ember restored the lid action after six hours and kept holding the PC.",
    };
  }
  if (s.manual.active) {
    const sub = s.manual.unlimited
      ? "A manual hold is keeping it up until you end it."
      : s.manual.mode === "until"
        ? `A manual hold runs ${s.manual.mode_label.toLowerCase()}.`
        : `A manual hold ends in ${s.manual.countdown}.`;
    return { key: "manual", lines: ["Holding this PC", "awake."], sub };
  }
  if (s.command_holds.length > 0 && s.agents_working === 0) {
    const first = s.command_holds[0];
    const sub =
      s.command_holds.length === 1
        ? `Command hold: ${first.label} (${first.countdown} left).`
        : `${s.command_holds.length} command holds active (including ${first.label}).`;
    return { key: "command", lines: ["Holding this PC", "awake."], sub };
  }
  if (!s.watching) {
    return {
      key: "off",
      lines: ["Watching", "is off."],
      sub: "Ember holds nothing awake while watching is off. Turn it back on to follow your agents again.",
    };
  }
  if (s.agents_working > 0) {
    const names = [
      ...new Set(
        s.sessions.filter((x) => x.state === "working").map((x) => x.agent_name),
      ),
    ];
    const agentPart =
      names.length === 1
        ? `${names[0]} is working`
        : names.length === 2
          ? `${names[0]} and ${names[1]} are working`
          : `${names.slice(0, 2).join(", ")} and ${names.length - 2} more are working`;
    const sub =
      s.command_holds.length > 0
        ? `${agentPart}, plus ${plural(s.command_holds.length, "command hold", "command holds")}.`
        : `${agentPart}.`;
    return { key: "agents", lines: ["Holding this PC", "awake."], sub };
  }
  if (s.engaged) {
    return { key: "settling", lines: ["Finishing up."], sub: "Releasing the hold as the remaining activity settles." };
  }
  return {
    key: "idle",
    lines: ["Standing by."],
    sub:
      s.watched_agents > 0
        ? `Watching ${plural(s.watched_agents, "agent", "agents")}; nothing is working right now.`
        : "No coding agents detected on this machine yet.",
  };
}

function readings(s: Snapshot): { k: string; v: string }[] {
  const battery = !s.battery.present
    ? "Not present"
    : `${s.battery.percent ?? "—"}% · ${s.battery.plugged_in ? "plugged in" : "on battery"}${
        s.battery.saver_on ? " · saver on" : ""
      }`;
  const lid = s.lid.held
    ? `${duration(s.lid.held_secs)} of ${s.lid.cap_hours}h`
    : s.lid.proof_enabled
      ? "Armed"
      : "Off";
  return [
    { k: "Held for", v: s.engaged || s.want_awake ? duration(s.engaged_for_secs) : "—" },
    { k: "Agents", v: `${s.agents_working} working · ${s.watched_agents} watched` },
    { k: "Battery", v: battery },
    { k: "Lid hold", v: lid },
  ];
}

export function HomePage({ onViewAgents }: { onViewAgents: () => void }) {
  const { snapshot, settings } = useReady();
  const { apply, setWatching } = useStore();
  const { run, busy, error: actionError } = useAction();
  const [customOpen, setCustomOpen] = useState(false);
  const copy = stateCopy(snapshot);
  const rows = readings(snapshot);
  const lidUsable = snapshot.lid.present && snapshot.capabilities.lid_proof_available;
  const batteryBlocked = snapshot.blocker === "battery_saver" || snapshot.blocker === "battery_low";
  const manualPaused = snapshot.manual.active && batteryBlocked;
  const sessions = snapshot.sessions.slice().sort((a,b) => Number(b.state === "working") - Number(a.state === "working") || b.working_for_secs-a.working_for_secs);

  return <div className="page page--awake awake-workspace">
    <div className="awake-overview">
    <section className={`hold-surface${snapshot.engaged ? " is-engaged" : ""}`} aria-label="Current hold">
      <div className="hold-surface__status">
        <div>
          <h1 className="state__line">{copy.lines.join(" ")}</h1>
          <p className="state__sub">{copy.sub}</p>
        </div>

      </div>
      <div className="hold-toolbar">
        <span className="hold-toolbar__label">
          {snapshot.paused ? "Ember · paused" : manualPaused ? "Manual hold · paused" : "Manual hold"}
        </span>
        <div className="actions">
          {snapshot.paused ? <>
            <Button variant="primary" disabled={busy} onClick={() => run(() => api.setPaused(false))}>Resume</Button>
          </> : manualPaused ? <>
            <Button disabled={busy} onClick={() => run(() => api.stopManual())}>Cancel hold</Button>
          </> : snapshot.manual.active ? <>
            <Button variant="primary" disabled={busy} onClick={() => run(() => api.stopManual())}>End hold</Button>
            <Button disabled={busy} onClick={() => run(() => api.extendManual(1800))}>+30m</Button>
            <Button disabled={busy} onClick={() => run(() => api.extendManual(3600))}>+1h</Button>
          </> : <>
            <Button disabled={busy} onClick={() => run(() => api.startManual(1800))}>30m</Button>
            <Button disabled={busy} onClick={() => run(() => api.startManual(3600))}>1h</Button>
            <Button disabled={busy} onClick={() => run(() => api.startManual(7200))}>2h</Button>
            <Button disabled={busy} onClick={() => setCustomOpen(true)}>Custom{"\u2026"}</Button>
            <Button disabled={busy} onClick={() => run(() => api.startManualUnlimited())}>Until released</Button>
          </>}
        </div>
      </div>
      {actionError && <p className="meta" role="alert">{actionError}</p>}
    </section>
    <section className="awake-summary" aria-label="Hold and device status">
      {rows.map((row,index) => {
        let label = row.k;
        let value = row.v;
        if (index === 0) {
          if (manualPaused) {
            label = "Manual hold";
            value = snapshot.manual.unlimited ? "Paused" : `Paused · ${snapshot.manual.countdown}`;
          } else if (batteryBlocked) {
            label = "Held for";
            value = "Paused";
          } else if (snapshot.manual.active && !snapshot.manual.unlimited) {
            label = "Remaining";
            value = snapshot.manual.countdown;
          }
        }
        return <div className="summary-reading" key={row.k}>
          <span>{label}</span>
          <strong>{value}</strong>
        </div>;
      })}
    </section>
    </div>

    <section className="awake-automation" aria-label="Automatic holds">
      <div className={`automation-option${settings.watching ? " is-enabled" : ""}`}>
        <Radar size={19} className="automation-option__icon" aria-hidden="true" />
        <div className="automation-option__copy">
          <div className="ctrl__label">Watch for agents</div>
          <p className="ctrl__hint">
            {settings.watching
              ? `Hold automatically while any of your ${snapshot.watched_agents} watched tools is working.`
              : "Turn on to hold automatically while any coding agent is working."}
          </p>
        </div>
        <div className="automation-option__control">
          <span aria-hidden="true">{settings.watching ? "On" : "Off"}</span>
          <Switch label="Watch for agents" checked={settings.watching} onChange={next => void setWatching(next)} />
        </div>
      </div>
      <div className={`automation-option${settings.lid_proof ? " is-enabled" : ""}`}>
        <Laptop size={19} className="automation-option__icon" aria-hidden="true" />
        <div className="automation-option__copy">
          <div className="ctrl__label">Lid-proof</div>
          <p className="ctrl__hint">{!lidUsable ? "No lid switch available." : snapshot.lid.note || "Keep working with the lid closed during a hold."}</p>
        </div>
        <div className="automation-option__control">
          <span aria-hidden="true">{!lidUsable ? "Unavailable" : settings.lid_proof ? "On" : "Off"}</span>
          <Switch label="Lid-proof" checked={settings.lid_proof} disabled={!lidUsable} onChange={next => apply({lid_proof:next})} />
        </div>
      </div>
    </section>

    {snapshot.command_holds.length > 0 && (
      <section className="awake-sessions awake-commands" aria-label="Active command holds">
        <div className="sechead">
          <h2 className="h2">
            Command holds <span className="count-label">{snapshot.command_holds.length} active</span>
          </h2>
        </div>
        <div className="active-session-list">
          {snapshot.command_holds.map((hold) => (
            <div className="active-session" key={hold.id}>
              <Terminal size={18} className="command-hold-icon" aria-hidden="true" />
              <div>
                <span>{hold.label}</span>
                <small>
                  {hold.id}
                  {hold.pid ? ` · PID ${hold.pid}` : ""}
                  {hold.connection_bound ? " · ember run" : ""}
                </small>
              </div>
              <span className="active-session__time">{hold.countdown} left</span>
              <Button
                variant="ghost"
                size="sm"
                disabled={busy}
                onClick={() => run(() => api.endCommandHold(hold.id))}
              >
                End
              </Button>
            </div>
          ))}
        </div>
      </section>
    )}

    <section className="awake-sessions">
      <div className="sechead"><h2 className="h2">Sessions <span className="count-label">{sessions.length} open {"\u00b7"} {snapshot.agents_working} working</span></h2>
        <Button variant="ghost" size="sm" onClick={onViewAgents}>View agents</Button></div>
      {sessions.length ? <div className="active-session-list">{sessions.map(session =>
        <div className="active-session" key={`${session.agent}:${session.session_id}`}>
          <AgentIcon agent={session.agent} size={20} />
          <div><span>{session.agent_name}</span><small>{session.folder}</small></div>
          <span className="active-session__time">{session.state === "working" ? duration(session.working_for_secs) : "Idle"}</span>
        </div>
      )}</div> : <div className="awake-empty">
        <InterfaceIcon name="agents" size={30} /><span>No agents working</span>
        <small>Start a coding agent. Its activity will appear here.</small>
      </div>}
    </section>

    {customOpen && <CustomHoldDialog open={customOpen} onClose={() => setCustomOpen(false)} />}
  </div>;
}
