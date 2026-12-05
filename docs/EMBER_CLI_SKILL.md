---
name: ember-keep-awake
description: Hold a Windows PC awake with the `ember` CLI during long-running builds, tests, deploys, or background jobs that outlive your turn.
---

# Using `ember` to Keep Windows Awake

Ember keeps this Windows PC awake while work is running. Coding-agent hooks already keep the PC awake during your active turn — **do not** start an `ember hold` for ordinary editing, reasoning, or short foreground tool calls.

Use the `ember` CLI **only** when work will outlive your own turn (for example: a detached/background build, a long integration test suite, a deploy, a migration, or a model/index job) or when running from a shell/script with no Ember hook installed.

## Rules

1. **Prefer `ember run` when wrapping a single command.** It ties the hold to the CLI's open connection so the hold releases automatically when the command finishes or dies, and it passes through the command's exact exit code.
2. **Pass `--pid <N>` whenever launching a detached/background process.** Ember automatically ends the hold the moment that process exits, even if your turn ends first.
3. **Always end holds you start manually.** Save the hold ID printed by `ember hold start` and run `ember hold end <id>` as soon as the work finishes (including in error/cleanup paths).
4. **Pick a realistic `--for` budget.** Command holds default to `2h` and cap at `12h`. Extend with `ember hold extend <id> 30m` only if the task genuinely runs longer.
5. **Never interfere with the user's holds.** `ember hold end` only affects command holds; never pass `--all` unless you started every active command hold.
6. **Respect Ember's safety rules.** Battery floor, Battery Saver, and Pause always win; do not try to work around them.

## Patterns

### Wrap a long command (preferred)

```powershell
ember run --label "cargo test --release" -- cargo test --release
```

If Ember is not running, `ember run` prints one short warning and still runs the command normally.

### Detached / background job tied to a PID

```powershell
$proc = Start-Process -FilePath "npm" -ArgumentList "run build" -PassThru
$hold = ember hold start --for 1h --label "npm run build" --pid $proc.Id
```

When `$proc` exits, Ember drops `$hold` automatically.

### Manual start, extend, and guaranteed end

```powershell
$hold = ember hold start --for 2h --label "deploy production"
try {
    # long-running deployment steps...
    # if running long: ember hold extend $hold 30m
} finally {
    if ($hold) { ember hold end $hold }
}
```

Ending an already-ended hold exits `0` safely.

## Quick Reference

| Command | Behavior |
| --- | --- |
| `ember hold start [--for 2h] [--label text] [--pid N] [--display]` | Starts a command hold and prints its ID (e.g. `ch_a1b2c3d4`). Default `2h`, max `12h`. Pass `--display` to keep the screen lit even if global display hold is off. |
| `ember hold extend [id] 30m` | Extends the hold (capped at 12h remaining). |
| `ember hold end [id]` | Ends the command hold (idempotent; exits `0` if already ended). |
| `ember pause [30m]` | Pauses Ember for a duration or indefinitely until resumed. |
| `ember resume` | Clears an active pause immediately. |
| `ember status [--json]` | Prints current awake state, active agents, manual hold, and command holds. |
| `ember run [--label text] [--display] -- <cmd>` | Holds awake while `<cmd>` runs, then releases and returns `<cmd>`'s exit code. |

- Add `--start-app` to any command if you want Ember started silently in the system tray when not already running. The CLI never opens the Ember window.
- Exit codes: `0` success, `1` operational error (e.g. Ember not running), `2` invalid arguments.
