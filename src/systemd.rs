//! Talking to systemd over D-Bus ([`crate::dbus`]): the state of units,
//! jobs (start, stop, ...) that are waited for, and unit files (enable,
//! disable). No `systemctl` is run.
//!
//! As root, the managers' private sockets are used, as systemctl does:
//! `/run/systemd/private`, and `/run/user/<uid>/systemd/private` for a
//! user's units. Others (`list`, `status` run without sudo) read the
//! system's units through the system bus.

use crate::dbus::{self, path_label, Arg, Connection, Value};
use crate::util::{is_root, user_ids};
use std::path::PathBuf;
use std::time::Duration;

const SYSTEMD: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT: &str = "org.freedesktop.systemd1.Unit";
/// How long a question may take (a job is waited for as long as it takes).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long asking for a job or changing unit files may take: systemd may
/// be busy (at boot, or reloading).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// A unit, of the system or of a user's manager.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    System(String),
    User { user: String, unit: String },
}

/// Connects to the system's manager (`user` None) or to a user's.
fn connect(user: Option<&str>) -> Result<Connection, String> {
    let (path, bus) = match user {
        None if is_root() => (PathBuf::from("/run/systemd/private"), false),
        None => (PathBuf::from("/run/dbus/system_bus_socket"), true),
        Some(u) => {
            let uid = user_ids(u).map(|(uid, _)| uid).ok_or_else(|| format!("no user {}", u))?;
            (PathBuf::from(format!("/run/user/{}/systemd/private", uid)), false)
        }
    };
    Connection::open(&path, bus, Some(ANSWER_TIMEOUT)).map_err(|e| match user {
        Some(u) => format!("{}'s systemd: {} (is it running? loginctl enable-linger {})", u, e, u),
        None => format!("systemd: {}", e),
    })
}

fn manager_call(c: &mut Connection, member: &str, args: &[Arg]) -> Result<Vec<Value>, String> {
    c.call(SYSTEMD, MANAGER_PATH, MANAGER, member, args).map_err(|e| e.to_string())
}

/// Makes systemd read the unit files again, as long as that takes.
fn reload(c: &mut Connection) -> Result<(), String> {
    c.set_timeout(None).map_err(|e| e.to_string())?;
    manager_call(c, "Reload", &[]).map(|_| ()).map_err(|e| format!("systemd daemon-reload: {}", e))
}

/// Whether a job ended well (as systemctl counts it).
fn job_ok(result: &str) -> bool {
    matches!(result, "done" | "skipped")
}

impl Target {
    pub fn unit(&self) -> &str {
        match self {
            Target::System(u) | Target::User { unit: u, .. } => u,
        }
    }

    fn user(&self) -> Option<&str> {
        match self {
            Target::System(_) => None,
            Target::User { user, .. } => Some(user),
        }
    }

    fn connect(&self) -> Result<Connection, String> {
        connect(self.user())
    }

    fn object(&self) -> String {
        format!("{}/unit/{}", MANAGER_PATH, path_label(self.unit()))
    }

    /// The interface of the unit's own kind (`...Service` for a
    /// `.service`), where `Result` is.
    fn kind_interface(&self) -> String {
        let kind = self.unit().rsplit('.').next().unwrap_or("");
        let mut k = kind.chars();
        let cap: String = k.next().map(|c| c.to_ascii_uppercase().to_string() + k.as_str()).unwrap_or_default();
        format!("org.freedesktop.systemd1.{}", cap)
    }

    fn get(&self, c: &mut Connection, iface: &str, name: &str) -> Result<String, dbus::Error> {
        let v = c.call(SYSTEMD, &self.object(), "org.freedesktop.DBus.Properties", "Get", &[Arg::Str(iface), Arg::Str(name)])?;
        Ok(v.first().map(|v| v.str().to_string()).unwrap_or_default())
    }

    /// `ActiveState` and `SubState`; empty when unknown.
    pub fn states(&self) -> (String, String) {
        let Ok(mut c) = self.connect() else { return Default::default() };
        let active = self.get(&mut c, UNIT, "ActiveState").unwrap_or_default();
        let sub = if active.is_empty() { String::new() } else { self.get(&mut c, UNIT, "SubState").unwrap_or_default() };
        (active, sub)
    }

    /// `ActiveState`; empty when unknown.
    pub fn active_state(&self) -> String {
        self.connect().ok().and_then(|mut c| self.get(&mut c, UNIT, "ActiveState").ok()).unwrap_or_default()
    }

    /// Running, or on the way there.
    pub fn is_active(&self) -> bool {
        matches!(self.active_state().as_str(), "active" | "reloading" | "activating")
    }

    /// How the unit last ended (`success`, `exit-code`, ...); empty for a
    /// kind of unit that has none.
    pub fn result(&self) -> Result<String, String> {
        let mut c = self.connect()?;
        match self.get(&mut c, &self.kind_interface(), "Result") {
            Err(e) if e.name.starts_with("org.freedesktop.DBus.Error.Unknown") => Ok(String::new()),
            r => r.map_err(|e| e.to_string()),
        }
    }

    /// Asks for a job (`StartUnit`, ...) and, with `wait`, waits for it to
    /// end, as long as it takes.
    fn job(&self, method: &str, wait: bool) -> Result<(), String> {
        // Over the system bus no signal would come: jobs are for root.
        if self.user().is_none() && !is_root() {
            return Err("needs root".into());
        }
        let mut c = self.connect()?;
        c.set_timeout(Some(REQUEST_TIMEOUT)).map_err(|e| e.to_string())?;
        c.keep_signals("JobRemoved");
        let path = manager_call(&mut c, method, &[Arg::Str(self.unit()), Arg::Str("replace")])?;
        let job = path.first().map(|v| v.str().to_string()).unwrap_or_default();
        if !wait {
            return Ok(());
        }
        c.set_timeout(None).map_err(|e| e.to_string())?;
        loop {
            // JobRemoved: id, job, unit, result.
            let s = c.signal().map_err(|e| format!("waiting for systemd: {}", e))?;
            if s.body.get(1).map(Value::str) == Some(job.as_str()) {
                let result = s.body.get(3).map(Value::str).unwrap_or("");
                return if job_ok(result) { Ok(()) } else { Err(format!("job {}", result)) };
            }
        }
    }

    pub fn start(&self) -> Result<(), String> {
        self.job("StartUnit", true)
    }

    pub fn stop(&self) -> Result<(), String> {
        self.job("StopUnit", true)
    }

    pub fn restart(&self) -> Result<(), String> {
        self.job("RestartUnit", true)
    }

    /// Restarts the unit if it runs.
    pub fn try_restart(&self) -> Result<(), String> {
        self.job("TryRestartUnit", true)
    }

    pub fn reload(&self) -> Result<(), String> {
        self.job("ReloadUnit", true)
    }

    /// Asks for a restart and does not wait for it.
    pub fn restart_no_wait(&self) -> Result<(), String> {
        self.job("RestartUnit", false)
    }

    /// Starts the unit at boot (as `systemctl enable`).
    pub fn enable(&self) -> Result<(), String> {
        let mut c = self.connect()?;
        c.set_timeout(Some(REQUEST_TIMEOUT)).map_err(|e| e.to_string())?;
        let r = manager_call(&mut c, "EnableUnitFiles", &[Arg::Strs(&[self.unit()]), Arg::Bool(false), Arg::Bool(false)])?;
        if r.get(1).is_some_and(|changes| !changes.list().is_empty()) {
            reload(&mut c)?;
        }
        Ok(())
    }

    /// No longer starts the unit at boot, and stops it (as `systemctl
    /// disable --now`).
    pub fn disable_and_stop(&self) -> Result<(), String> {
        let mut c = self.connect()?;
        c.set_timeout(Some(REQUEST_TIMEOUT)).map_err(|e| e.to_string())?;
        let disabled = manager_call(&mut c, "DisableUnitFiles", &[Arg::Strs(&[self.unit()]), Arg::Bool(false)]).and_then(|r| {
            if r.first().is_some_and(|changes| !changes.list().is_empty()) {
                reload(&mut c)?;
            }
            Ok(())
        });
        drop(c);
        // Stopped even when disabling failed.
        let stopped = self.stop();
        disabled.and(stopped)
    }

    /// Forgets that the unit failed; nothing to do for a unit not loaded.
    pub fn reset_failed(&self) {
        if let Ok(mut c) = self.connect() {
            let _ = manager_call(&mut c, "ResetFailedUnit", &[Arg::Str(self.unit())]);
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Target::System(u) => u.clone(),
            Target::User { user, unit } => format!("{} (user {})", unit, user),
        }
    }
}

/// A unit of the system.
pub fn system(unit: &str) -> Target {
    Target::System(unit.to_string())
}

/// Makes systemd read the unit files again (`systemctl daemon-reload`).
pub fn daemon_reload() -> Result<(), String> {
    reload(&mut connect(None)?)
}

/// The system's queued jobs: (unit, job type).
pub fn jobs() -> Result<Vec<(String, String)>, String> {
    let mut c = connect(None)?;
    let r = manager_call(&mut c, "ListJobs", &[])?;
    // a(usssoo): id, unit, type, state, job, unit's path.
    let field = |j: &Value, i: usize| j.list().get(i).map_or("", Value::str).to_string();
    Ok(r.first().map(|list| list.list().iter().map(|j| (field(j, 1), field(j, 2))).collect()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_and_their_kinds() {
        let t = Target::User { user: "pi".into(), unit: "app.socket".into() };
        assert_eq!(t.describe(), "app.socket (user pi)");
        assert_eq!(t.kind_interface(), "org.freedesktop.systemd1.Socket");
        assert_eq!(t.object(), "/org/freedesktop/systemd1/unit/app_2esocket");
        assert_eq!(system("a.service").unit(), "a.service");
        assert_eq!(system("a.service").kind_interface(), "org.freedesktop.systemd1.Service");
        assert!(job_ok("done") && job_ok("skipped") && !job_ok("failed") && !job_ok("canceled"));
    }
}
