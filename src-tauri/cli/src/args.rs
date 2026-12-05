//! Pure CLI argument parser for `ember`.

use crate::duration::parse_duration;
use crate::protocol::MAX_COMMAND_HOLD_SECS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    HoldStart {
        duration_secs: Option<u64>,
        label: Option<String>,
        pid: Option<u32>,
        keep_display: bool,
        json: bool,
        start_app: bool,
    },
    HoldExtend {
        id: Option<String>,
        add_secs: u64,
        json: bool,
        start_app: bool,
    },
    HoldEnd {
        id: Option<String>,
        all: bool,
        json: bool,
        start_app: bool,
    },
    Status {
        json: bool,
        start_app: bool,
    },
    Pause {
        duration_secs: Option<u64>,
        json: bool,
        start_app: bool,
    },
    Resume {
        json: bool,
        start_app: bool,
    },
    Run {
        label: Option<String>,
        duration_secs: Option<u64>,
        keep_display: bool,
        start_app: bool,
        program: String,
        args: Vec<String>,
    },
}

pub fn parse(argv: &[String]) -> Result<Command, String> {
    let args = if argv.is_empty() { &[] } else { &argv[1..] };
    if args.is_empty() {
        return Ok(Command::Help);
    }

    let mut start_app = false;
    let mut idx = 0;

    // Leading global flags before the subcommand.
    while idx < args.len() {
        match args[idx].as_str() {
            "-h" | "--help" | "help" => return Ok(Command::Help),
            "-V" | "--version" | "version" => return Ok(Command::Version),
            "--start-app" => {
                start_app = true;
                idx += 1;
            }
            s if s.starts_with('-') => {
                return Err(format!("Unknown option {s:?}. Run `ember --help` for usage."));
            }
            _ => break,
        }
    }

    if idx >= args.len() {
        return Err("Missing command. Run `ember --help` for usage.".to_string());
    }

    let sub = args[idx].as_str();
    let rest = &args[idx + 1..];

    match sub {
        "hold" => parse_hold(rest, start_app),
        "status" => parse_status(rest, start_app),
        "pause" => parse_pause(rest, start_app),
        "resume" => parse_resume(rest, start_app),
        "run" => parse_run(rest, start_app),
        other => Err(format!(
            "Unknown command {other:?}. Expected `hold`, `status`, `pause`, `resume`, or `run`."
        )),
    }
}

fn parse_hold(args: &[String], mut start_app: bool) -> Result<Command, String> {
    if args.is_empty() {
        return Err(
            "Missing `hold` subcommand. Expected `start`, `extend`, or `end`.".to_string(),
        );
    }

    let mut idx = 0;
    while idx < args.len() && args[idx].starts_with('-') {
        match args[idx].as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--start-app" => {
                start_app = true;
                idx += 1;
            }
            other => {
                return Err(format!("Unknown option {other:?} before hold subcommand."));
            }
        }
    }

    if idx >= args.len() {
        return Err(
            "Missing `hold` subcommand. Expected `start`, `extend`, or `end`.".to_string(),
        );
    }

    let action = args[idx].as_str();
    let rest = &args[idx + 1..];

    match action {
        "start" => parse_hold_start(rest, start_app),
        "extend" => parse_hold_extend(rest, start_app),
        "end" => parse_hold_end(rest, start_app),
        "-h" | "--help" | "help" => Ok(Command::Help),
        other => Err(format!(
            "Unknown `hold` subcommand {other:?}. Expected `start`, `extend`, or `end`."
        )),
    }
}

fn parse_hold_start(args: &[String], mut start_app: bool) -> Result<Command, String> {
    let mut duration_secs: Option<u64> = None;
    let mut label: Option<String> = None;
    let mut pid: Option<u32> = None;
    let mut keep_display = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--start-app" => start_app = true,
            "--display" => keep_display = true,
            "--json" => json = true,
            "--for" | "-f" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "Option `--for` requires a duration (e.g. `2h`).".to_string())?;
                let secs = parse_duration(val)?;
                if secs > MAX_COMMAND_HOLD_SECS {
                    return Err(format!(
                        "Duration {val:?} exceeds the maximum command hold length of {}h.",
                        MAX_COMMAND_HOLD_SECS / 3_600
                    ));
                }
                duration_secs = Some(secs);
            }
            s if s.starts_with("--for=") => {
                let val = &s["--for=".len()..];
                let secs = parse_duration(val)?;
                if secs > MAX_COMMAND_HOLD_SECS {
                    return Err(format!(
                        "Duration {val:?} exceeds the maximum command hold length of {}h.",
                        MAX_COMMAND_HOLD_SECS / 3_600
                    ));
                }
                duration_secs = Some(secs);
            }
            "--label" | "-l" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "Option `--label` requires text.".to_string())?;
                label = Some(val.clone());
            }
            s if s.starts_with("--label=") => {
                label = Some(s["--label=".len()..].to_string());
            }
            "--pid" | "-p" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "Option `--pid` requires a numeric process ID.".to_string())?;
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("Invalid PID {val:?}: expected a positive integer."))?;
                if parsed == 0 {
                    return Err("Invalid PID 0: expected a positive integer.".to_string());
                }
                pid = Some(parsed);
            }
            s if s.starts_with("--pid=") => {
                let val = &s["--pid=".len()..];
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("Invalid PID {val:?}: expected a positive integer."))?;
                if parsed == 0 {
                    return Err("Invalid PID 0: expected a positive integer.".to_string());
                }
                pid = Some(parsed);
            }
            other => {
                return Err(format!(
                    "Unexpected argument {other:?} for `ember hold start`."
                ));
            }
        }
        i += 1;
    }

    Ok(Command::HoldStart {
        duration_secs,
        label,
        pid,
        keep_display,
        json,
        start_app,
    })
}

fn parse_hold_extend(args: &[String], mut start_app: bool) -> Result<Command, String> {
    let mut json = false;
    let mut flag_dur: Option<u64> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--start-app" => start_app = true,
            "--json" => json = true,
            "--for" | "-f" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "Option `--for` requires a duration (e.g. `30m`).".to_string())?;
                flag_dur = Some(parse_duration(val)?);
            }
            s if s.starts_with("--for=") => {
                flag_dur = Some(parse_duration(&s["--for=".len()..])?);
            }
            s if s.starts_with('-') => {
                return Err(format!("Unknown option {s:?} for `ember hold extend`."));
            }
            val => positional.push(val.to_string()),
        }
        i += 1;
    }

    let (id, add_secs) = match (positional.as_slice(), flag_dur) {
        ([], Some(dur)) => (None, dur),
        ([id], Some(dur)) => (Some(id.clone()), dur),
        ([dur_str], None) => (None, parse_duration(dur_str)?),
        ([id, dur_str], None) => (Some(id.clone()), parse_duration(dur_str)?),
        ([], None) => {
            return Err("Usage: ember hold extend [id] <duration> (for example: 30m).".to_string());
        }
        _ => {
            return Err("Too many arguments for `ember hold extend [id] <duration>`.".to_string());
        }
    };

    if add_secs > MAX_COMMAND_HOLD_SECS {
        return Err(format!(
            "Extension duration exceeds the maximum hold length of {}h.",
            MAX_COMMAND_HOLD_SECS / 3_600
        ));
    }

    Ok(Command::HoldExtend {
        id,
        add_secs,
        json,
        start_app,
    })
}

fn parse_hold_end(args: &[String], mut start_app: bool) -> Result<Command, String> {
    let mut all = false;
    let mut json = false;
    let mut id: Option<String> = None;

    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--start-app" => start_app = true,
            "--all" => all = true,
            "--json" => json = true,
            s if s.starts_with('-') => {
                return Err(format!("Unknown option {s:?} for `ember hold end`."));
            }
            val => {
                if id.is_some() {
                    return Err("Too many arguments for `ember hold end [id]`.".to_string());
                }
                id = Some(val.to_string());
            }
        }
    }

    if all && id.is_some() {
        return Err("Cannot pass both a hold ID and `--all`.".to_string());
    }

    Ok(Command::HoldEnd {
        id,
        all,
        json,
        start_app,
    })
}

fn parse_status(args: &[String], mut start_app: bool) -> Result<Command, String> {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => json = true,
            "--start-app" => start_app = true,
            other => return Err(format!("Unknown option {other:?} for `ember status`.")),
        }
    }
    Ok(Command::Status { json, start_app })
}

fn parse_pause(args: &[String], mut start_app: bool) -> Result<Command, String> {
    let mut duration_secs: Option<u64> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => json = true,
            "--start-app" => start_app = true,
            "--for" | "-f" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "Option `--for` requires a duration (e.g. `30m`).".to_string())?;
                let secs = parse_duration(val)?;
                if secs > MAX_COMMAND_HOLD_SECS {
                    return Err(format!(
                        "Pause duration {val:?} exceeds the maximum of {}h.",
                        MAX_COMMAND_HOLD_SECS / 3_600
                    ));
                }
                duration_secs = Some(secs);
            }
            s if s.starts_with("--for=") => {
                let val = &s["--for=".len()..];
                let secs = parse_duration(val)?;
                if secs > MAX_COMMAND_HOLD_SECS {
                    return Err(format!(
                        "Pause duration {val:?} exceeds the maximum of {}h.",
                        MAX_COMMAND_HOLD_SECS / 3_600
                    ));
                }
                duration_secs = Some(secs);
            }
            s if s.starts_with('-') => {
                return Err(format!("Unknown option {s:?} for `ember pause`."));
            }
            val => {
                if duration_secs.is_some() {
                    return Err("Too many arguments for `ember pause [duration]`.".to_string());
                }
                let secs = parse_duration(val)?;
                if secs > MAX_COMMAND_HOLD_SECS {
                    return Err(format!(
                        "Pause duration {val:?} exceeds the maximum of {}h.",
                        MAX_COMMAND_HOLD_SECS / 3_600
                    ));
                }
                duration_secs = Some(secs);
            }
        }
        i += 1;
    }

    Ok(Command::Pause {
        duration_secs,
        json,
        start_app,
    })
}

fn parse_resume(args: &[String], mut start_app: bool) -> Result<Command, String> {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => json = true,
            "--start-app" => start_app = true,
            other => return Err(format!("Unknown option {other:?} for `ember resume`.")),
        }
    }
    Ok(Command::Resume { json, start_app })
}

fn parse_run(args: &[String], mut start_app: bool) -> Result<Command, String> {
    let mut label: Option<String> = None;
    let mut duration_secs: Option<u64> = None;
    let mut keep_display = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                i += 1;
                break;
            }
            "-h" | "--help" => return Ok(Command::Help),
            "--start-app" => start_app = true,
            "--display" => keep_display = true,
            "--label" | "-l" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "Option `--label` requires text.".to_string())?;
                label = Some(val.clone());
            }
            s if s.starts_with("--label=") => {
                label = Some(s["--label=".len()..].to_string());
            }
            "--for" | "-f" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "Option `--for` requires a duration (e.g. `2h`).".to_string())?;
                let secs = parse_duration(val)?;
                if secs > MAX_COMMAND_HOLD_SECS {
                    return Err(format!(
                        "Duration {val:?} exceeds the maximum command hold length of {}h.",
                        MAX_COMMAND_HOLD_SECS / 3_600
                    ));
                }
                duration_secs = Some(secs);
            }
            s if s.starts_with("--for=") => {
                let val = &s["--for=".len()..];
                let secs = parse_duration(val)?;
                if secs > MAX_COMMAND_HOLD_SECS {
                    return Err(format!(
                        "Duration {val:?} exceeds the maximum command hold length of {}h.",
                        MAX_COMMAND_HOLD_SECS / 3_600
                    ));
                }
                duration_secs = Some(secs);
            }
            s if s.starts_with('-') => {
                return Err(format!(
                    "Unknown option {s:?} for `ember run`. Put `--` before the command."
                ));
            }
            _ => {
                // Allow `ember run npm test` without explicit `--` too.
                break;
            }
        }
        i += 1;
    }

    if i >= args.len() {
        return Err("Usage: ember run [--label text] -- <command> [args...]".to_string());
    }

    let program = args[i].clone();
    let cmd_args = args[i + 1..].to_vec();

    Ok(Command::Run {
        label,
        duration_secs,
        keep_display,
        start_app,
        program,
        args: cmd_args,
    })
}

pub const HELP_TEXT: &str = "\
ember — Keep your Windows PC awake from the command line

USAGE:
  ember hold start [--for <dur>] [--label <text>] [--pid <N>] [--display] [--start-app]
  ember hold extend [id] <dur> [--start-app]
  ember hold end [id | --all] [--start-app]
  ember status [--json] [--start-app]
  ember pause [dur] [--json] [--start-app]
  ember resume [--json] [--start-app]
  ember run [--label <text>] [--display] [--start-app] -- <command> [args...]

OPTIONS:
  --for <dur>      Hold duration (e.g. 30m, 2h, 1h30m; default 2h, max 12h)
  --label <text>   Human-readable label shown in Ember and notifications
  --pid <N>        Automatically end the hold when process N exits
  --display        Keep the display lit for this hold even if global display hold is off
  --json           Emit machine-readable JSON output
  --start-app      Start Ember hidden in the system tray if not running
  -h, --help       Show this help
  -V, --version    Show version

EXIT CODES:
  0  Success (or child exit code 0 for `ember run`)
  1  Operational error (Ember not running, unknown hold id, etc.)
  2  Usage or argument error
";

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_hold_start_flags() {
        let cmd = parse(&v(&[
            "ember",
            "hold",
            "start",
            "--for",
            "2h",
            "--label",
            "npm run build",
            "--pid",
            "1234",
            "--display",
            "--start-app",
        ]))
        .unwrap();
        assert_eq!(
            cmd,
            Command::HoldStart {
                duration_secs: Some(7_200),
                label: Some("npm run build".into()),
                pid: Some(1234),
                keep_display: true,
                json: false,
                start_app: true,
            }
        );
    }

    #[test]
    fn parses_hold_extend_with_and_without_id() {
        assert_eq!(
            parse(&v(&["ember", "hold", "extend", "30m"])).unwrap(),
            Command::HoldExtend {
                id: None,
                add_secs: 1_800,
                json: false,
                start_app: false,
            }
        );
        assert_eq!(
            parse(&v(&["ember", "hold", "extend", "ch_deadbeef", "45m"])).unwrap(),
            Command::HoldExtend {
                id: Some("ch_deadbeef".into()),
                add_secs: 2_700,
                json: false,
                start_app: false,
            }
        );
    }

    #[test]
    fn parses_hold_end_variants() {
        assert_eq!(
            parse(&v(&["ember", "hold", "end"])).unwrap(),
            Command::HoldEnd {
                id: None,
                all: false,
                json: false,
                start_app: false,
            }
        );
        assert_eq!(
            parse(&v(&["ember", "hold", "end", "ch_12345678"])).unwrap(),
            Command::HoldEnd {
                id: Some("ch_12345678".into()),
                all: false,
                json: false,
                start_app: false,
            }
        );
        assert_eq!(
            parse(&v(&["ember", "hold", "end", "--all"])).unwrap(),
            Command::HoldEnd {
                id: None,
                all: true,
                json: false,
                start_app: false,
            }
        );
        assert!(parse(&v(&["ember", "hold", "end", "ch_1", "--all"])).is_err());
    }

    #[test]
    fn parses_status_and_run_commands() {
        assert_eq!(
            parse(&v(&["ember", "--start-app", "status", "--json"])).unwrap(),
            Command::Status {
                json: true,
                start_app: true,
            }
        );
        assert_eq!(
            parse(&v(&[
                "ember",
                "run",
                "--label",
                "full build",
                "--display",
                "--",
                "npm",
                "run",
                "build",
                "--watch"
            ]))
            .unwrap(),
            Command::Run {
                label: Some("full build".into()),
                duration_secs: None,
                keep_display: true,
                start_app: false,
                program: "npm".into(),
                args: v(&["run", "build", "--watch"]),
            }
        );
    }

    #[test]
    fn parses_pause_and_resume_commands() {
        assert_eq!(
            parse(&v(&["ember", "pause"])).unwrap(),
            Command::Pause {
                duration_secs: None,
                json: false,
                start_app: false,
            }
        );
        assert_eq!(
            parse(&v(&["ember", "pause", "30m", "--json"])).unwrap(),
            Command::Pause {
                duration_secs: Some(1_800),
                json: true,
                start_app: false,
            }
        );
        assert_eq!(
            parse(&v(&["ember", "resume", "--start-app"])).unwrap(),
            Command::Resume {
                json: false,
                start_app: true,
            }
        );
        assert!(parse(&v(&["ember", "pause", "24h"])).is_err());
    }

    #[test]
    fn rejects_excessive_duration_and_bad_usage() {
        assert!(parse(&v(&["ember", "hold", "start", "--for", "24h"])).is_err());
        assert!(parse(&v(&["ember", "hold", "start", "--pid", "0"])).is_err());
        assert!(parse(&v(&["ember", "hold", "extend"])).is_err());
        assert!(parse(&v(&["ember", "run", "--"])).is_err());
        assert!(parse(&v(&["ember", "bogus"])).is_err());
    }
}
