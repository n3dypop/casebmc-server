//! The user's commands: start, stop, logs and the rest (`install` and
//! `check` are in [`crate::install`], `doctor` in [`crate::doctor`]).

use crate::docker;
use crate::paths::Paths;
use crate::stack::{self, Mode, Stack};
use crate::state;
use crate::steps::{self, compose, make_dirs};
use crate::systemd::{self, Target};
use crate::units::{self, main_target, monitor_unit, stack_unit};
use crate::util::{local_datetime, run_shown, user_ids};
use serde_json::{json, Value};
use std::process::Command;
use std::time::Duration;

/// Names what failed: `starting web.service: job failed`.
fn doing(what: &str, t: &Target, r: Result<(), String>) -> Result<(), String> {
    r.map_err(|e| format!("{} {}: {}", what, t.describe(), e))
}

/// Enables a unit and starts it, the start waited for.
fn enable_and_start(t: &Target) -> Result<(), String> {
    doing("enabling", t, t.enable())?;
    doing("starting", t, t.start())
}

/// Starts the stack now and at every boot.
pub fn start(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    enable_and_start(&main_target(&s))?;
    if s.mode() == Mode::Unit {
        enable_and_start(&systemd::system(&monitor_unit(name)))?;
    }
    Ok(())
}

fn needs_force(s: &Stack, what: &str, force: bool) -> Result<(), String> {
    if s.spec.critical && !force {
        return Err(format!("{} is critical{}; {} it with --force", s.name, describe_of(s), what));
    }
    Ok(())
}

fn describe_of(s: &Stack) -> String {
    if s.spec.description.is_empty() {
        String::new()
    } else {
        format!(" ({})", s.spec.description)
    }
}

/// Stops the stack and no longer starts it at boot. Its monitor stops first
/// and runs `on_down`.
pub fn stop(paths: &Paths, name: &str, force: bool) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    needs_force(&s, "stop", force)?;
    if s.mode() == Mode::Unit {
        let m = systemd::system(&monitor_unit(name));
        doing("stopping", &m, m.disable_and_stop())?;
    }
    let t = main_target(&s);
    doing("stopping", &t, t.disable_and_stop())
}

pub fn restart(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    if s.mode() == Mode::Schedule {
        return Err(format!("{} runs at set times and keeps nothing running; `casebmc-server run {}` runs it now", name, name));
    }
    let t = main_target(&s);
    doing("restarting", &t, t.restart())
}

/// Re-reads the stack's settings without stopping it (its `reload`).
pub fn reload(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    if s.spec.reload.is_none() {
        return Err(format!("{} has no reload; use restart", name));
    }
    let t = main_target(&s);
    if !t.is_active() {
        return Err(format!("{} is not running", name));
    }
    match s.mode() {
        Mode::Unit => steps::reload(paths, name),
        _ => doing("reloading", &t, t.reload()),
    }
}

/// Runs a schedule now, and waits for it.
pub fn run_now(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    if s.mode() != Mode::Schedule {
        return Err(format!("{} has no schedule; run is for stacks that run at set times", name));
    }
    println!("running {} (logs: casebmc-server logs {})", name, name);
    let t = systemd::system(&stack_unit(name));
    let r = doing("running", &t, t.start());
    if let Some(v) = state::read_json(&paths.last_run(name)) {
        println!(
            "{}: {}",
            v["time"].as_u64().map(local_datetime).unwrap_or_default(),
            if v["ok"].as_bool() == Some(true) { "done".to_string() } else { format!("failed ({})", v["result"].as_str().unwrap_or("?")) }
        );
    }
    r
}

/// Runs the stack's `setup` again.
pub fn setup(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let cmd = s.spec.setup.clone().ok_or_else(|| format!("{} has no setup", name))?;
    make_dirs(paths, &s)?;
    run_shown(s.sh(paths, &cmd), "setup")
}

/// Logs: the containers' (compose), the journal of the unit, or the
/// monitor's. `args` go to `docker compose logs` or `journalctl`.
pub fn logs(paths: &Paths, name: &str, of_monitor: bool, args: &[String]) -> Result<(), String> {
    run_shown(logs_command(paths, name, of_monitor, args)?, "the logs")
}

/// The last `lines` lines of the logs (the dashboard's).
pub fn logs_tail(paths: &Paths, name: &str, of_monitor: bool, lines: u32) -> Result<Command, String> {
    let s = Stack::load(paths, name)?;
    let n = lines.to_string();
    let args: Vec<String> = if s.mode() == Mode::Compose && !of_monitor {
        vec!["--no-color".into(), "--tail".into(), n]
    } else {
        vec!["-n".into(), n, "-o".into(), "short-iso".into()]
    };
    logs_command(paths, name, of_monitor, &args)
}

fn logs_command(paths: &Paths, name: &str, of_monitor: bool, args: &[String]) -> Result<Command, String> {
    let s = Stack::load(paths, name)?;
    let mut c;
    if s.mode() == Mode::Compose && !of_monitor {
        c = compose(paths, &s);
        c.arg("logs");
        if args.is_empty() {
            c.args(["--tail", "100"]);
        }
    } else {
        c = Command::new("journalctl");
        c.arg("--no-pager");
        match (of_monitor, main_target(&s)) {
            (true, _) => {
                c.arg("-u").arg(monitor_unit(name));
            }
            (false, Target::User { user, unit }) => {
                let uid = user_ids(&user).map(|(u, _)| u).ok_or_else(|| format!("no user {}", user))?;
                c.arg(format!("_SYSTEMD_USER_UNIT={}", unit)).arg(format!("_UID={}", uid));
            }
            // A schedule's journal is its run's, not its timer's.
            (false, Target::System(_)) if s.mode() == Mode::Schedule => {
                c.arg("-u").arg(stack_unit(name));
            }
            (false, Target::System(unit)) => {
                c.arg("-u").arg(unit);
            }
        }
        if args.is_empty() {
            c.args(["-n", "100"]);
        }
    }
    c.args(args);
    Ok(c)
}

/// This machine's host name up to the first dot (what `{host}` in links means).
fn short_hostname() -> String {
    let h = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    h.trim().split('.').next().unwrap_or("").to_string()
}

/// One line per stack.
pub fn list(paths: &Paths) -> String {
    let row = |a: &str, b: &str, c: &str, d: &str, e: &str| format!("{:<16} {:<9} {:<11} {:<9} {}\n", a, b, c, d, e);
    let mut out = row("NAME", "MODE", "RUNNING", "MONITOR", "DETAIL");
    for name in stack::names(paths) {
        match Stack::load(paths, &name) {
            Ok(s) => {
                let st = state::read(paths, &name);
                let word = st.as_ref().and_then(|v| v["state"].as_str()).unwrap_or("-");
                let detail = st.as_ref().and_then(|v| v["detail"].as_str()).unwrap_or("");
                let running = main_target(&s).active_state();
                out.push_str(&row(&name, s.mode().word(), if running.is_empty() { "?" } else { &running }, word, detail));
            }
            Err(e) => out.push_str(&row(&name, "?", "?", "-", &e)),
        }
    }
    out
}

/// Every stack as JSON (the dashboard's list): what `list` shows, and the
/// monitor's whole state. `running` is empty when unknown (a unit of a
/// user's manager, asked by another user).
pub fn list_json(paths: &Paths) -> Value {
    let host = short_hostname();
    let stacks = stack::names(paths).into_iter().map(|name| match Stack::load(paths, &name) {
        Ok(s) => {
            let schedule = s.mode() == Mode::Schedule;
            json!({
                "name": name,
                "label": s.label(),
                "description": s.spec.description,
                "mode": s.mode().word(),
                "critical": s.spec.critical,
                "reload": s.spec.reload.is_some(),
                "schedule": s.spec.schedule,
                "running": main_target(&s).active_state(),
                "monitor": state::read(paths, &name),
                "last_run": if schedule { state::read_json(&paths.last_run(&name)) } else { None },
                "links": s.links(&host).into_iter().map(|(name, url)| json!({ "name": name, "url": url })).collect::<Vec<_>>(),
            })
        }
        Err(e) => json!({ "name": name, "error": e }),
    });
    Value::Array(stacks.collect())
}

/// The stack, its units, its monitor (and its containers).
pub fn status(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let t = main_target(&s);
    println!("{}{}: {}", name, describe_of(&s), s.mode().word());
    println!("monitor: {}", state::describe(paths, name));
    if let Some(serde_json::Value::Object(values)) = state::read(paths, name).and_then(|v| v.get("values").cloned()) {
        println!("values (services.list.{}.values.<key> in casebmc):", name);
        for (k, v) in values {
            println!("  {} = {}", k, v);
        }
    }
    if s.spec.critical {
        println!("critical: stop and remove need --force");
    }
    for (n, u) in s.links(&short_hostname()) {
        println!("link: {} {}", n, u);
    }
    println!();
    let mut units = vec![t];
    if s.mode() == Mode::Schedule {
        units.push(systemd::system(&stack_unit(name)));
    }
    units.push(systemd::system(&monitor_unit(name)));
    for u in units {
        let (active, sub) = u.states();
        println!("{}: {}", u.describe(), if active.is_empty() { "?".into() } else { format!("{} ({})", active, sub) });
    }
    if s.mode() == Mode::Compose {
        match docker::containers(name, Duration::from_secs(15)) {
            Ok(list) if list.is_empty() => println!("no containers"),
            Ok(list) => list.iter().for_each(|c| println!("container {}: {}", c.name, c.status)),
            Err(e) => println!("containers: {}", e),
        }
    }
    println!("logs: casebmc-server logs {} [--monitor]", name);
    Ok(())
}

/// Stops the stack (its monitor runs `on_down`) and removes its units, its
/// files and its state; `purge` also its secrets and `STATE_DIR`. A unit
/// stack's own unit keeps running: only casebmc-server lets go of it. A
/// stack whose `stack.toml` no longer loads is removed with `--force`.
pub fn remove(paths: &Paths, name: &str, force: bool, purge: bool) -> Result<(), String> {
    if !stack::is_stack_name(name) || !paths.stack(name).is_dir() {
        return Stack::load(paths, name).map(|_| ());
    }
    match Stack::load(paths, name) {
        Ok(s) => {
            needs_force(&s, "remove", force)?;
            if s.mode() == Mode::Unit {
                let m = systemd::system(&monitor_unit(name));
                doing("stopping", &m, m.disable_and_stop())?;
                println!("{} keeps running; casebmc-server no longer watches it", main_target(&s).describe());
            } else {
                let t = main_target(&s);
                doing("stopping", &t, t.disable_and_stop())?;
                // A schedule's run, if one is going.
                let _ = systemd::system(&stack_unit(name)).stop();
            }
        }
        Err(e) if !force => return Err(format!("{}; it cannot be checked, so `remove {} --force` removes it", e, name)),
        Err(e) => {
            println!("{}; removing it all the same", e);
            for u in units::all_units(name) {
                let _ = systemd::system(&u).disable_and_stop();
            }
        }
    }
    units::remove(&paths.units, name).map_err(|e| format!("removing the units: {}", e))?;
    systemd::daemon_reload()?;
    for u in units::all_units(name) {
        systemd::system(&u).reset_failed();
    }
    let rm = |p: std::path::PathBuf| match std::fs::remove_file(&p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => println!("cannot remove {}: {}", p.display(), e),
        _ => {}
    };
    rm(paths.state_file(name));
    rm(paths.env_file(name));
    rm(paths.last_run(name));
    std::fs::remove_dir_all(paths.stack(name)).map_err(|e| format!("{}: {}", paths.stack(name).display(), e))?;
    if purge {
        for d in [paths.secrets(name), paths.lib_dir(name)] {
            if d.exists() {
                std::fs::remove_dir_all(&d).map_err(|e| format!("{}: {}", d.display(), e))?;
            }
        }
    } else {
        println!("kept {} and {} (--purge removes them)", paths.secrets(name).display(), paths.data(name).display());
    }
    println!("{} removed", name);
    Ok(())
}
