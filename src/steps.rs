//! The steps the units run (`_before-start`, `_compose-up`, `_exec`, ...)
//! and what the package's scripts call (`_regen`, `_prerm`).

use crate::paths::Paths;
use crate::stack::{self, Mode, Stack};
use crate::state;
use crate::systemd;
use crate::units::{self, monitor_unit, stack_unit, timer_unit};
use crate::util::{atomic_write, make_dir, run_quiet, run_shown, unix_secs, user_ids};
use serde_json::json;
use std::process::Command;

/// How long `docker compose up --wait` waits for the containers to be
/// running and healthy.
const WAIT_TIMEOUT_SECS: u32 = 180;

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
    let owner = match s.spec.user.as_deref() {
        Some(user) => Some(user_ids(user).ok_or_else(|| format!("no user `{}` on this machine (user in stack.toml)", user))?),
        None => None,
    };
    let secrets = paths.secrets(&s.name);
    if !secrets.is_dir() {
        make_dir(&secrets, 0o700).map_err(|err| e(&secrets, err))?;
    }
    make_dir(&paths.lib_dir(&s.name), 0o755).map_err(|err| e(&paths.lib_dir(&s.name), err))?;
    let data = paths.data(&s.name);
    if !data.is_dir() {
        make_dir(&data, 0o755).map_err(|err| e(&data, err))?;
    }
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::chown(&data, Some(uid), Some(gid)).map_err(|err| e(&data, err))?;
    }
    Ok(())
}

/// `ExecStartPre`: `before_start`, with `ENV_FILE`'s directory there.
pub fn before_start(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    make_dir(&paths.env_dir(), 0o700).map_err(|e| format!("{}: {}", paths.env_dir().display(), e))?;
    match &s.spec.before_start {
        Some(cmd) => run_shown(s.sh(paths, cmd), "before_start"),
        None => Ok(()),
    }
}

/// `ExecStart` of a compose stack: the containers, and their health checks.
pub fn compose_up(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let mut c = compose(paths, &s);
    c.args(["up", "-d", "--remove-orphans", "--wait", "--wait-timeout", &WAIT_TIMEOUT_SECS.to_string()]);
    run_shown(c, &format!("docker compose up of {}", name))
}

/// `ExecStopPost` of a local stack (`_stopped`), and part of
/// `_compose-down`: when the stack failed and no monitor runs to say so,
/// the state says it. That is a start that failed (the monitor never
/// started), or a stop that failed (the program ended with an error, or
/// had to be killed, after the monitor had stopped): systemd counts the
/// unit as failed, and so does the state, until the next start.
pub fn stopped(paths: &Paths, name: &str) -> Result<(), String> {
    let result = std::env::var("SERVICE_RESULT").unwrap_or_else(|_| "success".into());
    if result != "success" && !systemd::system(&monitor_unit(name)).is_active() {
        state::write_down(paths, name, &format!("{} failed ({})", stack_unit(name), result));
    }
    Ok(())
}

/// `ExecStopPost` of a compose stack (after a stop and after a failed
/// start): the containers go; volumes and data stay.
pub fn compose_down(paths: &Paths, name: &str) -> Result<(), String> {
    stopped(paths, name)?;
    let s = Stack::load(paths, name)?;
    let mut c = compose(paths, &s);
    c.args(["down", "--remove-orphans"]);
    run_shown(c, &format!("docker compose down of {}", name))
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
        .and_then(|_| atomic_write(&p, v.to_string().as_bytes(), 0o644))
        .map_err(|e| format!("{}: {}", p.display(), e))
}

/// `ExecReload`, and `reload` of a unit stack: the stack's `reload`.
pub fn reload(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let cmd = s.spec.reload.clone().ok_or_else(|| format!("{} has no reload; use restart", name))?;
    run_shown(s.sh(paths, &cmd), "reload")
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
            run_quiet(systemd::systemctl(&["disable", "--now", &u]));
        }
    }
}
