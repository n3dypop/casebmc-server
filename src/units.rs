//! The systemd unit files of a stack. `install` writes them into
//! `/etc/systemd/system` from the `stack.toml`:
//!
//! - `casebmc-server-stack@<name>.service`: compose (`up` / `down`), local
//!   (`exec`, kept running) or the run of a schedule;
//! - `casebmc-server-stack@<name>.timer`: the schedule;
//! - `casebmc-server-monitor@<name>.service`: the monitor. It starts with
//!   the stack (or its timer) and stops first, so that `on_down` runs while
//!   the stack is still there. With `unit`, it starts at boot on its own.

use crate::paths::PROGRAM;
use crate::stack::{self, Mode, Stack};
use crate::systemd::Target;
use crate::util::atomic_write;
use std::path::Path;

const DOC: &str = "https://github.com/n3dypop/casebmc-server";

pub fn stack_unit(name: &str) -> String {
    format!("casebmc-server-stack@{}.service", name)
}

pub fn timer_unit(name: &str) -> String {
    format!("casebmc-server-stack@{}.timer", name)
}

pub fn monitor_unit(name: &str) -> String {
    format!("casebmc-server-monitor@{}.service", name)
}

/// Every unit file a stack may have.
pub fn all_units(name: &str) -> [String; 3] {
    [stack_unit(name), timer_unit(name), monitor_unit(name)]
}

/// What starting the stack starts: its service, its timer, or the existing
/// unit it names.
pub fn main_target(s: &Stack) -> Target {
    match s.mode() {
        Mode::Compose | Mode::Exec => Target::System(stack_unit(&s.name)),
        Mode::Schedule => Target::System(timer_unit(&s.name)),
        Mode::Unit => {
            let unit = s.spec.unit.clone().unwrap_or_default();
            match &s.spec.user {
                Some(user) => Target::User { user: user.clone(), unit },
                None => Target::System(unit),
            }
        }
    }
}

/// `%` is special in unit files.
fn esc(s: &str) -> String {
    s.replace('%', "%%")
}

/// The unit files of a stack: (file name, contents).
pub fn render(s: &Stack) -> Vec<(String, String)> {
    let n = &s.name;
    let desc = if s.spec.description.is_empty() { format!("Stack {}", n) } else { esc(&s.spec.description) };
    let head = format!(
        "# Written by casebmc-server from {}; do not edit:\n# `casebmc-server install {}` writes it again.\n",
        s.dir.join(stack::FILE).display(),
        n
    );
    let user = s.spec.user.as_ref().map(|u| format!("User={}\n", u)).unwrap_or_default();
    let pre = if s.spec.before_start.is_some() { format!("ExecStartPre=+{} _before-start {}\n", PROGRAM, n) } else { String::new() };
    let reload = if s.spec.reload.is_some() { format!("ExecReload=+{} _reload {}\n", PROGRAM, n) } else { String::new() };
    // Units the stack starts after and, at shutdown, stops before (its monitor too).
    let after = if s.spec.after.is_empty() { String::new() } else { format!("After={}\n", s.spec.after.join(" ")) };
    let (stack_u, timer_u, mon_u) = (stack_unit(n), timer_unit(n), monitor_unit(n));
    let mut out = Vec::new();
    let monitor_deps = match s.mode() {
        Mode::Compose => {
            out.push((
                stack_u.clone(),
                format!(
                    "{head}[Unit]\nDescription={desc} (casebmc-server)\nDocumentation={DOC}\n\
                     # Wants, not Requires: Docker restarting (an upgrade, with live-restore) does not stop the stack.\n\
                     Wants=docker.service network-online.target\nAfter=docker.service containerd.service network-online.target\n{after}\
                     Wants={mon_u}\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\n{pre}ExecStart={PROGRAM} _compose-up {n}\n\
                     # After a stop and after a failed start alike (a failed start is shown as down).\n\
                     ExecStopPost={PROGRAM} _compose-down {n}\n{reload}\
                     # Long enough to pull images on an SD card; --wait-timeout bounds the wait for health.\n\
                     TimeoutStartSec=30min\nTimeoutStopSec=3min\n\n[Install]\nWantedBy=multi-user.target\n"
                ),
            ));
            format!("BindsTo={stack_u}\nAfter={stack_u} docker.service network-online.target\n")
        }
        Mode::Exec => {
            out.push((
                stack_u.clone(),
                format!(
                    "{head}[Unit]\nDescription={desc} (casebmc-server)\nDocumentation={DOC}\n\
                     Wants=network-online.target\nAfter=network-online.target\n{after}Wants={mon_u}\n\n\
                     [Service]\nType=exec\n{user}{pre}ExecStart={PROGRAM} _exec {n}\n\
                     # A failed start is shown as down.\nExecStopPost=+{PROGRAM} _stopped {n}\n\
                     {reload}Restart=on-failure\nRestartSec=5\n\n\
                     [Install]\nWantedBy=multi-user.target\n"
                ),
            ));
            format!("BindsTo={stack_u}\nAfter={stack_u} network-online.target\n")
        }
        Mode::Schedule => {
            let when = s.spec.schedule.as_deref().unwrap_or_default();
            out.push((
                stack_u.clone(),
                format!(
                    "{head}[Unit]\nDescription={desc} (casebmc-server)\nDocumentation={DOC}\n\
                     Wants=network-online.target\nAfter=network-online.target\n{after}\n\
                     [Service]\nType=oneshot\n{user}{pre}ExecStart={PROGRAM} _exec {n}\nExecStopPost=+{PROGRAM} _ran {n}\n\
                     TimeoutStartSec=2h\n# A background job: everything else goes first.\nNice=10\nIOSchedulingClass=idle\n"
                ),
            ));
            out.push((
                timer_u.clone(),
                format!(
                    "{head}[Unit]\nDescription={desc} at {} (casebmc-server)\nDocumentation={DOC}\nWants={mon_u}\n\n\
                     [Timer]\nOnCalendar={}\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n",
                    esc(when),
                    stack::on_calendar(when)
                ),
            ));
            format!("BindsTo={timer_u}\nAfter={timer_u}\n")
        }
        Mode::Unit => match main_target(s) {
            Target::System(u) => format!("Wants=network-online.target\nAfter={u} network-online.target\n"),
            Target::User { .. } => "Wants=network-online.target\nAfter=network-online.target\n".into(),
        },
    };
    let install = if s.mode() == Mode::Unit { "\n[Install]\nWantedBy=multi-user.target\n" } else { "" };
    out.push((
        mon_u,
        format!(
            "{head}[Unit]\nDescription=Monitor of stack {n} (casebmc-server)\nDocumentation={DOC}\n{monitor_deps}{after}\n\
             [Service]\nExecStart={PROGRAM} _monitor {n}\n\
             # Whether the stack stopped, the host shuts down or the monitor failed, on_down runs;\n\
             # a restart of the monitor alone while the stack is up hands over without it.\n\
             ExecStopPost={PROGRAM} _monitor-stop {n}\nRestart=always\nRestartSec=5\nTimeoutStopSec=2min\n{install}"
        ),
    ));
    out
}

/// Writes the stack's unit files into `dir` and removes the ones it no
/// longer has; returns the names of those that changed.
pub fn write(dir: &Path, s: &Stack) -> std::io::Result<Vec<String>> {
    let files = render(s);
    let mut changed = Vec::new();
    std::fs::create_dir_all(dir)?;
    for (name, body) in &files {
        let p = dir.join(name);
        if std::fs::read_to_string(&p).ok().as_deref() != Some(body.as_str()) {
            atomic_write(&p, body.as_bytes(), 0o644)?;
            changed.push(name.clone());
        }
    }
    for name in all_units(&s.name) {
        let p = dir.join(&name);
        if !files.iter().any(|(f, _)| *f == name) && p.exists() {
            std::fs::remove_file(&p)?;
            changed.push(name);
        }
    }
    Ok(changed)
}

/// Whether the unit files in `dir` are the ones `render` makes.
pub fn up_to_date(dir: &Path, s: &Stack) -> bool {
    let files = render(s);
    files.iter().all(|(n, b)| std::fs::read_to_string(dir.join(n)).ok().as_deref() == Some(b.as_str()))
        && all_units(&s.name).iter().all(|n| files.iter().any(|(f, _)| f == n) || !dir.join(n).exists())
}

pub fn remove(dir: &Path, name: &str) -> std::io::Result<()> {
    for u in all_units(name) {
        match std::fs::remove_file(dir.join(u)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack::Spec;

    fn stack(toml: &str) -> Stack {
        Stack { name: "web".into(), dir: "/etc/casebmc-server/stacks/web".into(), spec: Spec::parse(toml).unwrap() }
    }

    fn file<'a>(files: &'a [(String, String)], name: &str) -> &'a str {
        &files.iter().find(|(n, _)| n == name).unwrap_or_else(|| panic!("no {}", name)).1
    }

    #[test]
    fn compose_units() {
        let f = render(&stack("kind = \"compose\"\ndescription = \"Web 100%\"\nbefore_start = \"bin/env\"\nreload = \"r\""));
        assert_eq!(f.len(), 2);
        let s = file(&f, "casebmc-server-stack@web.service");
        assert!(s.contains("Description=Web 100%% (casebmc-server)\n"));
        assert!(
            s.contains("ExecStartPre=+/usr/sbin/casebmc-server _before-start web\nExecStart=/usr/sbin/casebmc-server _compose-up web\n")
        );
        assert!(s.contains("ExecStopPost=/usr/sbin/casebmc-server _compose-down web\n"));
        assert!(s.contains("ExecReload=+/usr/sbin/casebmc-server _reload web\n"));
        assert!(s.contains("Wants=casebmc-server-monitor@web.service\n") && s.contains("WantedBy=multi-user.target"));
        let m = file(&f, "casebmc-server-monitor@web.service");
        assert!(m.contains("BindsTo=casebmc-server-stack@web.service\nAfter=casebmc-server-stack@web.service docker.service"));
        assert!(!m.contains("[Install]"));
    }

    #[test]
    fn local_schedule_and_unit() {
        let f = render(&stack("kind = \"local\"\nexec = \"bin/run\"\nuser = \"pi\""));
        let s = file(&f, "casebmc-server-stack@web.service");
        assert!(s.contains("Type=exec\nUser=pi\nExecStart=/usr/sbin/casebmc-server _exec web\n"));
        assert!(s.contains("\nExecStopPost=+/usr/sbin/casebmc-server _stopped web\nRestart=on-failure\n"));
        assert!(!s.contains("ExecStartPre"));

        let f = render(&stack("kind = \"local\"\nexec = \"bin/run\"\nschedule = \"04:00\""));
        assert_eq!(f.len(), 3);
        let s = file(&f, "casebmc-server-stack@web.service");
        assert!(s.contains("Type=oneshot\nExecStart=/usr/sbin/casebmc-server _exec web\nExecStopPost=+/usr/sbin/casebmc-server _ran web\n"));
        assert!(!s.contains("[Install]"));
        let t = file(&f, "casebmc-server-stack@web.timer");
        assert!(t.contains("OnCalendar=*-*-* 04:00:00\nPersistent=true") && t.contains("Wants=casebmc-server-monitor@web.service"));
        assert!(file(&f, "casebmc-server-monitor@web.service").contains("BindsTo=casebmc-server-stack@web.timer\n"));

        let f = render(&stack("kind = \"local\"\nunit = \"tailscaled.service\""));
        assert_eq!(f.len(), 1);
        let m = file(&f, "casebmc-server-monitor@web.service");
        assert!(m.contains("After=tailscaled.service network-online.target\n") && m.ends_with("[Install]\nWantedBy=multi-user.target\n"));
        let s = stack("kind = \"local\"\nunit = \"app.socket\"\nuser = \"pi\"");
        assert_eq!(main_target(&s), Target::User { user: "pi".into(), unit: "app.socket".into() });
    }

    #[test]
    fn order_and_priority() {
        let after = "after = [\"tailscaled.service\", \"b.mount\"]";
        let f = render(&stack(&format!("kind = \"compose\"\n{}", after)));
        let s = file(&f, "casebmc-server-stack@web.service");
        assert!(s.contains("After=docker.service containerd.service network-online.target\nAfter=tailscaled.service b.mount\n"));
        assert!(file(&f, "casebmc-server-monitor@web.service").contains("After=tailscaled.service b.mount\n"));
        let f = render(&stack(&format!("kind = \"local\"\nunit = \"x.service\"\n{}", after)));
        assert!(file(&f, "casebmc-server-monitor@web.service").contains("After=tailscaled.service b.mount\n"));
        // Without it, no line.
        assert!(!render(&stack("kind = \"compose\"")).iter().any(|(_, b)| b.contains("tailscaled")));
        // A schedule's run gives way to everything else.
        let f = render(&stack("kind = \"local\"\nexec = \"x\"\nschedule = \"04:00\""));
        assert!(file(&f, "casebmc-server-stack@web.service").contains("Nice=10\nIOSchedulingClass=idle\n"));
    }

    #[test]
    fn writing_keeps_only_what_the_stack_has() {
        let d = tempfile::tempdir().unwrap();
        let sched = stack("kind = \"local\"\nexec = \"x\"\nschedule = \"04:00\"");
        assert_eq!(write(d.path(), &sched).unwrap().len(), 3);
        assert!(write(d.path(), &sched).unwrap().is_empty());
        assert!(up_to_date(d.path(), &sched));
        let exec = stack("kind = \"local\"\nexec = \"x\"");
        assert!(!up_to_date(d.path(), &exec));
        // The timer goes; the two others change.
        assert_eq!(write(d.path(), &exec).unwrap().len(), 3);
        assert!(!d.path().join("casebmc-server-stack@web.timer").exists());
        assert!(up_to_date(d.path(), &exec));
        remove(d.path(), "web").unwrap();
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }
}
