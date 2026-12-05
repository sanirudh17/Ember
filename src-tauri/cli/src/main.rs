//! `ember` — the standalone Windows console CLI for Ember.
//!
//! Built as a separate console subsystem binary so stdout/stderr, PowerShell
//! synchronous waits, Ctrl+C, and exact exit codes work reliably in every terminal.

mod args;
mod duration;
mod pipe;
mod protocol;
mod runner;

use crate::args::{Command, HELP_TEXT};
use crate::duration::format_duration;
use crate::pipe::{PipeError, connect_or_start};
use crate::protocol::{CliOp, CliStatus, EXIT_FAILURE, EXIT_OK, EXIT_USAGE};

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    let code = execute(&argv);
    std::process::exit(code);
}

fn execute(argv: &[String]) -> i32 {
    let cmd = match args::parse(argv) {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("ember: {msg}");
            return EXIT_USAGE;
        }
    };

    match cmd {
        Command::Help => {
            print!("{HELP_TEXT}");
            EXIT_OK
        }
        Command::Version => {
            println!("ember {}", env!("CARGO_PKG_VERSION"));
            EXIT_OK
        }
        Command::HoldStart {
            duration_secs,
            label,
            pid,
            keep_display,
            json,
            start_app,
        } => {
            let (conn, token) = match connect_or_start(start_app) {
                Ok(pair) => pair,
                Err(err) => return report_pipe_error(err, json),
            };
            match conn.request(
                CliOp::HoldStart {
                    duration_secs,
                    label,
                    pid,
                    keep_open: false,
                    keep_display,
                },
                &token,
            ) {
                Ok(resp) if resp.ok => {
                    if let Some(hold) = resp.hold {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&hold).unwrap_or_default()
                            );
                        } else {
                            // Print just the hold id so scripts can capture it cleanly.
                            println!("{}", hold.id);
                        }
                        EXIT_OK
                    } else {
                        eprintln!("ember: server returned no hold details.");
                        EXIT_FAILURE
                    }
                }
                Ok(resp) => {
                    report_error(
                        resp.message
                            .as_deref()
                            .unwrap_or("Failed to start command hold."),
                        json,
                    );
                    i32::from(resp.code)
                }
                Err(e) => {
                    report_error(&e, json);
                    EXIT_FAILURE
                }
            }
        }
        Command::HoldExtend {
            id,
            add_secs,
            json,
            start_app,
        } => {
            let (conn, token) = match connect_or_start(start_app) {
                Ok(pair) => pair,
                Err(err) => return report_pipe_error(err, json),
            };
            match conn.request(CliOp::HoldExtend { id, add_secs }, &token) {
                Ok(resp) if resp.ok => {
                    if let Some(hold) = resp.hold {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&hold).unwrap_or_default()
                            );
                        } else {
                            println!(
                                "Extended {} (+{}, {} remaining)",
                                hold.id,
                                format_duration(add_secs),
                                format_duration(hold.remaining_secs)
                            );
                        }
                        EXIT_OK
                    } else {
                        EXIT_OK
                    }
                }
                Ok(resp) => {
                    report_error(
                        resp.message
                            .as_deref()
                            .unwrap_or("Failed to extend command hold."),
                        json,
                    );
                    i32::from(resp.code)
                }
                Err(e) => {
                    report_error(&e, json);
                    EXIT_FAILURE
                }
            }
        }
        Command::HoldEnd {
            id,
            all,
            json,
            start_app,
        } => {
            let (conn, token) = match connect_or_start(start_app) {
                Ok(pair) => pair,
                Err(err) => return report_pipe_error(err, json),
            };
            match conn.request(CliOp::HoldEnd { id: id.clone(), all }, &token) {
                Ok(resp) if resp.ok => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": true,
                                "ended_ids": resp.ended_ids,
                                "already_ended": resp.already_ended,
                            })
                        );
                    } else if resp.already_ended {
                        match id {
                            Some(id) => println!("Hold {id} is not active (already ended)."),
                            None => println!("No active command holds."),
                        }
                    } else if resp.ended_ids.len() == 1 {
                        println!("Ended hold {}.", resp.ended_ids[0]);
                    } else {
                        println!(
                            "Ended {} command holds ({}).",
                            resp.ended_ids.len(),
                            resp.ended_ids.join(", ")
                        );
                    }
                    EXIT_OK
                }
                Ok(resp) => {
                    report_error(
                        resp.message
                            .as_deref()
                            .unwrap_or("Failed to end command hold."),
                        json,
                    );
                    i32::from(resp.code)
                }
                Err(e) => {
                    report_error(&e, json);
                    EXIT_FAILURE
                }
            }
        }
        Command::Status { json, start_app } => {
            let (conn, token) = match connect_or_start(start_app) {
                Ok(pair) => pair,
                Err(err) => return report_pipe_error(err, json),
            };
            match conn.request(CliOp::Status, &token) {
                Ok(resp) if resp.ok => {
                    if let Some(status) = resp.status {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&status).unwrap_or_default()
                            );
                        } else {
                            print_status(&status);
                        }
                        EXIT_OK
                    } else {
                        eprintln!("ember: server returned no status payload.");
                        EXIT_FAILURE
                    }
                }
                Ok(resp) => {
                    report_error(
                        resp.message.as_deref().unwrap_or("Failed to read status."),
                        json,
                    );
                    i32::from(resp.code)
                }
                Err(e) => {
                    report_error(&e, json);
                    EXIT_FAILURE
                }
            }
        }
        Command::Pause {
            duration_secs,
            json,
            start_app,
        } => {
            let (conn, token) = match connect_or_start(start_app) {
                Ok(pair) => pair,
                Err(err) => return report_pipe_error(err, json),
            };
            match conn.request(CliOp::Pause { duration_secs }, &token) {
                Ok(resp) if resp.ok => {
                    if json {
                        if let Some(status) = resp.status {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&status).unwrap_or_default()
                            );
                        } else {
                            println!("{}", serde_json::json!({ "ok": true, "paused": true }));
                        }
                    } else if let Some(secs) = duration_secs {
                        println!("Paused Ember for {}.", format_duration(secs));
                    } else {
                        println!("Paused Ember until resumed.");
                    }
                    EXIT_OK
                }
                Ok(resp) => {
                    report_error(
                        resp.message.as_deref().unwrap_or("Failed to pause Ember."),
                        json,
                    );
                    i32::from(resp.code)
                }
                Err(e) => {
                    report_error(&e, json);
                    EXIT_FAILURE
                }
            }
        }
        Command::Resume { json, start_app } => {
            let (conn, token) = match connect_or_start(start_app) {
                Ok(pair) => pair,
                Err(err) => return report_pipe_error(err, json),
            };
            match conn.request(CliOp::Resume, &token) {
                Ok(resp) if resp.ok => {
                    if json {
                        if let Some(status) = resp.status {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&status).unwrap_or_default()
                            );
                        } else {
                            println!("{}", serde_json::json!({ "ok": true, "paused": false }));
                        }
                    } else {
                        println!("Resumed Ember.");
                    }
                    EXIT_OK
                }
                Ok(resp) => {
                    report_error(
                        resp.message.as_deref().unwrap_or("Failed to resume Ember."),
                        json,
                    );
                    i32::from(resp.code)
                }
                Err(e) => {
                    report_error(&e, json);
                    EXIT_FAILURE
                }
            }
        }
        Command::Run {
            label,
            duration_secs,
            keep_display,
            start_app,
            program,
            args,
        } => runner::run_command(label, duration_secs, keep_display, start_app, &program, &args),
    }
}

fn report_pipe_error(err: PipeError, json: bool) -> i32 {
    match err {
        PipeError::NotRunning => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "running": false,
                        "error": "Ember is not running. Start Ember or pass --start-app."
                    })
                );
            } else {
                eprintln!("ember: Ember is not running. Start Ember or pass --start-app.");
            }
            EXIT_FAILURE
        }
        PipeError::Other(msg) => {
            report_error(&msg, json);
            EXIT_FAILURE
        }
    }
}

fn report_error(msg: &str, json: bool) {
    if json {
        println!("{}", serde_json::json!({ "ok": false, "error": msg }));
    } else {
        eprintln!("ember: {msg}");
    }
}

fn print_status(st: &CliStatus) {
    println!("State:   {} ({})", st.status_word, st.reason);
    if let Some(label) = st.blocker_label.as_deref() {
        println!("Guard:   {label}");
    }
    if st.paused {
        if let Some(rem) = st.paused_remaining_secs {
            println!("Paused:  resumes in {}", format_duration(rem));
        } else {
            println!("Paused:  until resumed");
        }
    }
    if let Some(ref manual) = st.manual {
        if manual.unlimited {
            println!("Manual:  active (until released)");
        } else {
            println!(
                "Manual:  active ({} remaining)",
                format_duration(manual.remaining_secs)
            );
        }
    }
    if !st.working_agents.is_empty() {
        let names: Vec<String> = st
            .working_agents
            .iter()
            .map(|a| {
                if a.folder.is_empty() {
                    a.name.clone()
                } else {
                    format!("{} ({})", a.name, a.folder)
                }
            })
            .collect();
        println!("Agents:  {}", names.join(", "));
    } else {
        println!(
            "Agents:  none working (watching {})",
            if st.watching { "on" } else { "off" }
        );
    }
    if !st.command_holds.is_empty() {
        println!("Command holds ({}):", st.command_holds.len());
        for hold in &st.command_holds {
            let mut meta = vec![format!("{} remaining", format_duration(hold.remaining_secs))];
            if let Some(pid) = hold.pid {
                meta.push(format!("pid {pid}"));
            }
            if hold.connection_bound {
                meta.push("ember run".to_string());
            }
            println!("  {}  {}  [{}]", hold.id, hold.label, meta.join(", "));
        }
    } else {
        println!("Command holds: none");
    }
    let power = match st.battery_percent {
        Some(pct) => format!(
            "{pct}% ({}{})",
            if st.plugged_in { "AC" } else { "battery" },
            if st.saver_on { ", Battery Saver" } else { "" }
        ),
        None => "AC power".to_string(),
    };
    println!(
        "Power:   {}{}",
        power,
        if st.lid_held { " · lid hold active" } else { "" }
    );
}
