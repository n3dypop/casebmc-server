//! What the commands do: start, stop, logs and the rest, and the steps the
//! units run (`_start`, `_exec`, ...).

use crate::monitor;
use crate::paths::Paths;
use crate::stack::{self, Mode, Stack};
use crate::units::{self, main_target, monitor_unit, stack_unit, systemctl, timer_unit, Target};
use crate::util::{local_datetime, make_dir, output_of, run_shown, unix_secs, user_ids};
use serde_json::json;
use std::process::{Command, Stdio};

/// How long `docker compose up --wait` waits for the containers to be
/// running and healthy.
const WAIT_TIMEOUT_SECS: u32 = 180;

fn run(mut c: Command, what: &str) -> Result<(), String> {
    c.stdin(Stdio::null());
    run_shown(c, what)
}

/// `docker compose` for one stack (project name: the stack's name).
pub fn compose(paths: &Paths, s: &Stack) -> Command {
    let mut c = Command::new("docker");
    c.args(["compose", "--project-name", &s.name]).arg("--project-directory").arg(&s.dir).arg("-f").arg(s.dir.join("compose.yaml"));
    let env = paths.env_file(&s.name);
    if env.is_file() {
        c.arg("--env-file").arg(env);
    }
    s.env(paths, &mut c);
    c
}

/// Creates the stack's directories outside its own: secrets (root only)
/// and `STATE_DIR` (its `user`'s).
pub fn make_dirs(paths: &Paths, s: &Stack) -> Result<(), String> {
    let e = |p: &std::path::Path, err: std::io::Error| format!("{}: {}", p.display(), err);
    let secrets = paths.secrets(&s.name);
    if !secrets.is_dir() {
        make_dir(&secrets, 0o700).map_err(|err| e(&secrets, err))?;
    }
    make_dir(&paths.lib_dir(&s.name), 0o755).map_err(|err| e(&paths.lib_dir(&s.name), err))?;
    let data = paths.data(&s.name);
    if !data.is_dir() {
        make_dir(&data, 0o755).map_err(|err| e(&data, err))?;
    }
    if let Some(user) = s.spec.user.as_deref() {
        if let Some((uid, gid)) = user_ids(user) {
            std::os::unix::fs::chown(&data, Some(uid), Some(gid)).map_err(|err| e(&data, err))?;
        }
    }
    Ok(())
}

// ---- the steps the units run ----

/// `ExecStartPre`: `before_start`, with `ENV_FILE`'s directory there.
pub fn before_start(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    make_dir(&paths.env_dir(), 0o700).map_err(|e| format!("{}: {}", paths.env_dir().display(), e))?;
    match &s.spec.before_start {
        Some(cmd) => run(s.sh(paths, cmd), "before_start"),
        None => Ok(()),
    }
}

/// `ExecStart` of a compose stack: the containers, and their health checks.
pub fn compose_up(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let mut c = compose(paths, &s);
    c.args(["up", "-d", "--remove-orphans", "--wait", "--wait-timeout", &WAIT_TIMEOUT_SECS.to_string()]);
    run(c, &format!("docker compose up of {}", name))
}

/// `ExecStopPost` of a compose stack (after a stop and after a failed
/// start): the containers go; volumes and data stay.
pub fn compose_down(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let mut c = compose(paths, &s);
    c.args(["down", "--remove-orphans"]);
    run(c, &format!("docker compose down of {}", name))
}

/// `ExecStart` of a local stack or a schedule: becomes `exec`.
pub fn exec(paths: &Paths, name: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let s = Stack::load(paths, name)?;
    let cmd = s.spec.exec.clone().ok_or_else(|| format!("{} has no exec", name))?;
    let err = s.sh(paths, &cmd).exec();
    Err(format!("cannot run sh: {}", err))
}

/// `ExecStopPost` of a schedule's run: keeps the result for the monitor.
pub fn ran(paths: &Paths, name: &str) -> Result<(), String> {
    let result = std::env::var("SERVICE_RESULT").unwrap_or_else(|_| "unknown".into());
    let v = json!({
        "time": unix_secs(),
        "ok": result == "success",
        "result": result,
        "exit_code": std::env::var("EXIT_CODE").unwrap_or_default(),
        "exit_status": std::env::var("EXIT_STATUS").unwrap_or_default(),
    });
    let p = paths.last_run(name);
    make_dir(&paths.lib_dir(name), 0o755)
        .and_then(|_| crate::util::atomic_write(&p, v.to_string().as_bytes(), 0o644))
        .map_err(|e| format!("{}: {}", p.display(), e))
}

/// `ExecReload`, and `reload` of a unit stack: the stack's `reload`.
pub fn do_reload(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let cmd = s.spec.reload.clone().ok_or_else(|| format!("{} has no reload; use restart", name))?;
    run(s.sh(paths, &cmd), "reload")
}

// ---- commands ----

fn sysctl(args: &[&str], what: &str) -> Result<(), String> {
    run(systemctl(args), what)
}

/// Starts the stack now and at every boot.
pub fn start(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    match s.mode() {
        Mode::Compose | Mode::Exec => sysctl(&["enable", "--now", &stack_unit(name)], "systemctl enable --now"),
        Mode::Schedule => sysctl(&["enable", "--now", &timer_unit(name)], "systemctl enable --now"),
        Mode::Unit => {
            let t = main_target(&s);
            run(t.systemctl(&["enable", "--now"]), &format!("starting {}", t.describe()))?;
            sysctl(&["enable", "--now", &monitor_unit(name)], "systemctl enable --now")
        }
    }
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
    match s.mode() {
        Mode::Compose | Mode::Exec => sysctl(&["disable", "--now", &stack_unit(name)], "systemctl disable --now"),
        Mode::Schedule => sysctl(&["disable", "--now", &timer_unit(name)], "systemctl disable --now"),
        Mode::Unit => {
            sysctl(&["disable", "--now", &monitor_unit(name)], "systemctl disable --now")?;
            let t = main_target(&s);
            run(t.systemctl(&["disable", "--now"]), &format!("stopping {}", t.describe()))
        }
    }
}

pub fn restart(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    match s.mode() {
        Mode::Schedule => Err(format!("{} runs at set times and keeps nothing running; `casebmc-server run {}` runs it now", name, name)),
        Mode::Compose | Mode::Exec => sysctl(&["restart", &stack_unit(name)], "systemctl restart"),
        Mode::Unit => {
            let t = main_target(&s);
            run(t.systemctl(&["restart"]), &format!("restarting {}", t.describe()))
        }
    }
}

/// Re-reads the stack's settings without stopping it (its `reload`).
pub fn reload(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    if s.spec.reload.is_none() {
        return Err(format!("{} has no reload; use restart", name));
    }
    if !main_target(&s).is_active() {
        return Err(format!("{} is not running", name));
    }
    match s.mode() {
        Mode::Unit => do_reload(paths, name),
        _ => sysctl(&["reload", &stack_unit(name)], "systemctl reload"),
    }
}

/// Runs a schedule now, and waits for it.
pub fn run_now(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    if s.mode() != Mode::Schedule {
        return Err(format!("{} has no schedule; run is for stacks that run at set times", name));
    }
    println!("running {} (logs: casebmc-server logs {})", name, name);
    let r = sysctl(&["start", &stack_unit(name)], "the run");
    if let Some(v) = monitor::read_json(&paths.last_run(name)) {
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
    run(s.sh(paths, &cmd), "setup")
}

/// Logs: the containers' (compose), the journal of the unit, or the
/// monitor's. `args` go to `docker compose logs` or `journalctl`.
pub fn logs(paths: &Paths, name: &str, of_monitor: bool, args: &[String]) -> Result<(), String> {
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
            (false, Target::System(_)) if s.mode() == Mode::Unit => {
                c.arg("-u").arg(s.spec.unit.clone().unwrap_or_default());
            }
            (false, Target::System(_)) => {
                c.arg("-u").arg(stack_unit(name));
            }
        }
        if args.is_empty() {
            c.args(["-n", "100"]);
        }
    }
    c.args(args);
    run_shown(c, "the logs")
}

fn active_word(t: &Target) -> String {
    let w = t.show("ActiveState");
    if w.is_empty() {
        "?".into()
    } else {
        w
    }
}

/// One line per stack.
pub fn list(paths: &Paths) -> String {
    let mut out = format!("{:<16} {:<9} {:<11} {:<9} {}\n", "NAME", "KIND", "RUNNING", "MONITOR", "DETAIL");
    for name in stack::names(paths) {
        match Stack::load(paths, &name) {
            Ok(s) => {
                let st = monitor::read_state(paths, &name);
                let word = st.as_ref().and_then(|v| v["state"].as_str()).unwrap_or("-").to_string();
                let detail = st.as_ref().and_then(|v| v["detail"].as_str()).unwrap_or("").to_string();
                out.push_str(&format!(
                    "{:<16} {:<9} {:<11} {:<9} {}\n",
                    name,
                    s.mode().word(),
                    active_word(&main_target(&s)),
                    word,
                    detail
                ));
            }
            Err(e) => out.push_str(&format!("{:<16} {:<9} {:<11} {:<9} {}\n", name, "?", "?", "-", e)),
        }
    }
    out
}

/// The stack, its units, its monitor (and its containers).
pub fn status(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let t = main_target(&s);
    println!("{}{}: {}", name, describe_of(&s), s.mode().word());
    println!("monitor: {}", monitor::describe(paths, name));
    if let Some(serde_json::Value::Object(values)) = monitor::read_state(paths, name).and_then(|v| v.get("values").cloned()) {
        println!("values (services.list.{}.values.<key> in casebmc):", name);
        for (k, v) in values {
            println!("  {} = {}", k, v);
        }
    }
    if s.spec.critical {
        println!("critical: stop and remove need --force");
    }
    println!();
    let mut c = t.systemctl(&["status", "--no-pager", "--lines=5"]);
    if s.mode() == Mode::Schedule {
        c.arg(stack_unit(name));
    }
    let _ = c.stdin(Stdio::null()).status();
    let _ = systemctl(&["status", "--no-pager", "--lines=5", &monitor_unit(name)]).stdin(Stdio::null()).status();
    if s.mode() == Mode::Compose {
        println!();
        let mut c = compose(paths, &s);
        c.args(["ps", "-a"]);
        run_shown(c, "docker compose ps")?;
    }
    Ok(())
}

/// Stops the stack (its monitor runs `on_down`) and removes its units, its
/// files and its state; `purge` also its secrets and `STATE_DIR`. A unit
/// stack's own unit keeps running: only casebmc-server lets go of it.
pub fn remove(paths: &Paths, name: &str, force: bool, purge: bool) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    needs_force(&s, "remove", force)?;
    match s.mode() {
        Mode::Compose | Mode::Exec => sysctl(&["disable", "--now", &stack_unit(name)], "systemctl disable --now")?,
        Mode::Schedule => {
            sysctl(&["disable", "--now", &timer_unit(name)], "systemctl disable --now")?;
            let _ = systemctl(&["stop", &stack_unit(name)]).stdin(Stdio::null()).status();
        }
        Mode::Unit => {
            sysctl(&["disable", "--now", &monitor_unit(name)], "systemctl disable --now")?;
            println!("{} keeps running; casebmc-server no longer watches it", main_target(&s).describe());
        }
    }
    units::remove(&paths.units, name).map_err(|e| format!("removing the units: {}", e))?;
    units::daemon_reload()?;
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

/// Writes the units of every stack again (after an upgrade of
/// casebmc-server); returns how many changed.
pub fn regen(paths: &Paths) -> usize {
    let mut n = 0;
    for name in stack::names(paths) {
        match Stack::load(paths, &name) {
            Ok(s) => match units::write(&paths.units, &s) {
                Ok(c) => n += c.len(),
                Err(e) => eprintln!("casebmc-server: units of {}: {}", name, e),
            },
            Err(e) => eprintln!("casebmc-server: {}", e),
        }
    }
    n
}

/// Before the package goes: stops every stack (the monitors run
/// `on_down`) and no longer starts them. Unit stacks' own units keep
/// running.
pub fn prerm(paths: &Paths) {
    for name in stack::names(paths) {
        let units: Vec<String> = match Stack::load(paths, &name).map(|s| s.mode()) {
            Ok(Mode::Unit) => vec![monitor_unit(&name)],
            Ok(Mode::Schedule) => vec![timer_unit(&name), stack_unit(&name)],
            _ => vec![monitor_unit(&name), stack_unit(&name), timer_unit(&name)],
        };
        for u in units {
            let _ = systemctl(&["disable", "--now", &u]).stdin(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

/// The word of the monitor's state (tests and scripts).
pub fn state(paths: &Paths, name: &str) -> String {
    monitor::state_word(paths, name)
}

/// Whether a unit is known to systemd and running.
pub fn unit_running(unit: &str) -> bool {
    matches!(output_of(systemctl(&["show", "-P", "ActiveState", unit])).as_str(), "active" | "activating" | "reloading" | "deactivating")
}
