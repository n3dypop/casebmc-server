//! Talking to systemd: `systemctl` for the system's units and for a user's
//! (`--user -M <user>@`). systemctl is kept rather than D-Bus: it is a small
//! program, called on commands and once per check of an exec or unit stack,
//! and it prints the errors people expect.

use crate::util::{run_captured, run_quiet, run_shown};
use std::process::Command;
use std::time::Duration;

/// A unit, of the system or of a user's manager.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    System(String),
    User { user: String, unit: String },
}

impl Target {
    pub fn unit(&self) -> &str {
        match self {
            Target::System(u) | Target::User { unit: u, .. } => u,
        }
    }

    /// `systemctl <args> <unit>`, with `--user -M <user>@` for a user's unit.
    pub fn systemctl(&self, args: &[&str]) -> Command {
        let mut c = Command::new("systemctl");
        if let Target::User { user, .. } = self {
            c.arg("--user").arg("-M").arg(format!("{}@", user));
        }
        c.args(args).arg(self.unit());
        c
    }

    /// A property (`ActiveState`, `Result`, ...); empty when unknown or when
    /// systemctl does not answer within 10 s.
    pub fn show(&self, property: &str) -> String {
        let o = run_captured(self.systemctl(&["show", "-P", property]), Duration::from_secs(10));
        if o.ok {
            o.stdout.trim().to_string()
        } else {
            String::new()
        }
    }

    /// `ActiveState` and `SubState`, read together; empty when unknown.
    pub fn states(&self) -> (String, String) {
        let o = run_captured(self.systemctl(&["show", "-p", "ActiveState", "-p", "SubState"]), Duration::from_secs(10));
        let get = |key: &str| {
            o.stdout.lines().find_map(|l| l.strip_prefix(key).and_then(|v| v.strip_prefix('='))).unwrap_or("").trim().to_string()
        };
        (get("ActiveState"), get("SubState"))
    }

    /// Running, or on the way there.
    pub fn is_active(&self) -> bool {
        matches!(self.show("ActiveState").as_str(), "active" | "reloading" | "activating")
    }

    /// `systemctl <args> <unit>`, its output shown; `what` names it in errors.
    pub fn run(&self, args: &[&str], what: &str) -> Result<(), String> {
        run_shown(self.systemctl(args), what)
    }

    /// `systemctl <args> <unit>` without output; whether it worked.
    pub fn quiet(&self, args: &[&str]) -> bool {
        run_quiet(self.systemctl(args))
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

/// `systemctl <args>` (no unit added).
pub fn systemctl(args: &[&str]) -> Command {
    let mut c = Command::new("systemctl");
    c.args(args);
    c
}

pub fn daemon_reload() -> Result<(), String> {
    run_shown(systemctl(&["daemon-reload"]), "systemctl daemon-reload")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_units_go_through_the_users_manager() {
        let t = Target::User { user: "pi".into(), unit: "app.socket".into() };
        let args: Vec<_> = t.systemctl(&["is-active"]).get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["--user", "-M", "pi@", "is-active", "app.socket"]);
        assert_eq!(t.describe(), "app.socket (user pi)");
        assert_eq!(system("a.service").unit(), "a.service");
    }
}
