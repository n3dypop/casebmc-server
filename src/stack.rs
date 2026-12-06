//! A stack: one directory, `/etc/casebmc-server/stacks/<name>/`, holding a
//! `stack.toml` and every file the stack uses (`compose.yaml`, scripts in
//! `bin/`, configuration). The name is the directory's.
//!
//! `stack.toml`:
//!
//! ```toml
//! kind = "compose"            # or "local"
//! description = "AdGuard Home"
//! label = "dns"               # on the OLED (default: the name)
//!
//! # kind = "local": one of
//! exec = "bin/run"            # kept running (restarted when it fails) ...
//! schedule = "04:00"          # ... or, with schedule, run at these times
//! unit = "tailscaled.service" # a service that is already there
//! user = "pi"                 # runs exec as this user; with unit, a user unit
//!
//! setup = "bin/setup"         # once, when the stack is first installed
//! before_start = "bin/env"    # before starting (fails: no start)
//! reload = "bin/reload"       # `casebmc-server reload`
//! check = "bin/probe"         # the monitor's check (exit 0: healthy)
//! on_up = "bin/announce"      # when the monitor finds it up ...
//! on_down = "bin/withdraw"    # ... and down (also when it stops)
//! info = "bin/info"           # key=value lines for casebmc, after each check
//! interval = 10               # seconds between checks
//! up_after = 3                # passing checks in a row to be up
//! down_after = 2              # failing checks in a row to be down
//! restart_after = 0           # restart after this many failing checks (0: never)
//! critical = false            # stop and remove need --force
//! ```
//!
//! Commands run with `sh -c` in the stack's directory, as root (`exec` as
//! `user`), with `bin/` first in `PATH` and `STACK`, `STACK_DIR`,
//! `STACK_USER`, `SECRETS_DIR`, `STATE_DIR` and `ENV_FILE` set.

use crate::paths::Paths;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const FILE: &str = "stack.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Compose,
    Local,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub kind: Kind,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub label: String,
    pub user: Option<String>,
    pub exec: Option<String>,
    pub schedule: Option<String>,
    pub unit: Option<String>,
    pub setup: Option<String>,
    pub before_start: Option<String>,
    pub reload: Option<String>,
    pub check: Option<String>,
    pub on_up: Option<String>,
    pub on_down: Option<String>,
    pub info: Option<String>,
    #[serde(default = "default_interval")]
    pub interval: u64,
    #[serde(default = "default_up_after")]
    pub up_after: u32,
    #[serde(default = "default_down_after")]
    pub down_after: u32,
    #[serde(default)]
    pub restart_after: u32,
    #[serde(default)]
    pub critical: bool,
}

fn default_interval() -> u64 {
    10
}
fn default_up_after() -> u32 {
    3
}
fn default_down_after() -> u32 {
    2
}

/// How a stack runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `docker compose up` / `down`.
    Compose,
    /// `exec`, kept running.
    Exec,
    /// `exec` at the times of `schedule`.
    Schedule,
    /// An existing systemd unit.
    Unit,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Mode::Compose => "compose",
            Mode::Exec => "local",
            Mode::Schedule => "schedule",
            Mode::Unit => "unit",
        }
    }
}

const UNIT_SUFFIXES: [&str; 6] = ["service", "socket", "timer", "path", "target", "mount"];

impl Spec {
    pub fn parse(text: &str) -> Result<Spec, String> {
        toml::from_str(text).map_err(|e| e.to_string().trim().replace('\n', " "))
    }

    pub fn mode(&self) -> Mode {
        match (self.kind, &self.unit, &self.schedule) {
            (Kind::Compose, _, _) => Mode::Compose,
            (Kind::Local, Some(_), _) => Mode::Unit,
            (Kind::Local, None, Some(_)) => Mode::Schedule,
            (Kind::Local, None, None) => Mode::Exec,
        }
    }

    pub fn commands(&self) -> [(&'static str, &Option<String>); 8] {
        [
            ("exec", &self.exec),
            ("setup", &self.setup),
            ("before_start", &self.before_start),
            ("reload", &self.reload),
            ("check", &self.check),
            ("on_up", &self.on_up),
            ("on_down", &self.on_down),
            ("info", &self.info),
        ]
    }

    /// What is wrong with it, for a stack in `dir`.
    pub fn problems(&self, dir: &Path) -> Vec<String> {
        let mut e = Vec::new();
        match self.kind {
            Kind::Compose => {
                if !dir.join("compose.yaml").is_file() {
                    e.push("kind = \"compose\" needs a compose.yaml".to_string());
                }
                for (k, v) in [("exec", &self.exec), ("schedule", &self.schedule), ("unit", &self.unit), ("user", &self.user)] {
                    if v.is_some() {
                        e.push(format!("{} is only for kind = \"local\"", k));
                    }
                }
            }
            Kind::Local => match (&self.exec, &self.unit) {
                (None, None) => e.push("kind = \"local\" needs exec or unit".into()),
                (Some(_), Some(_)) => e.push("exec and unit cannot both be set".into()),
                (None, Some(_)) if self.schedule.is_some() => e.push("schedule goes with exec, not with unit".into()),
                _ => {}
            },
        }
        if let Some(u) = &self.user {
            if !is_user_name(u) {
                e.push(format!("user `{}` is not a user name", u));
            }
        }
        if let Some(u) = &self.unit {
            if !is_unit_name(u) {
                e.push(format!("unit `{}` is not a unit name (like tailscaled.service)", u));
            } else if u.starts_with("casebmc-server-") {
                e.push(format!("unit `{}` is one of casebmc-server's own", u));
            }
        }
        if let Some(s) = &self.schedule {
            if !is_calendar(s) {
                e.push(format!("schedule `{}` is neither HH:MM nor a systemd calendar event", s));
            }
        }
        for (k, v) in self.commands() {
            if let Some(c) = v {
                if c.trim().is_empty() || c.contains('\0') {
                    e.push(format!("{} is empty", k));
                }
            }
        }
        if self.mode() == Mode::Schedule {
            if self.reload.is_some() {
                e.push("reload does not go with schedule (nothing keeps running)".into());
            }
            if self.restart_after > 0 {
                e.push("restart_after does not go with schedule".into());
            }
        }
        if self.description.chars().count() > 200 || self.description.chars().any(char::is_control) {
            e.push("description: at most 200 characters, on one line".into());
        }
        if self.label.chars().count() > 32 || self.label.chars().any(char::is_control) {
            e.push("label: at most 32 characters, on one line".into());
        }
        if !(1..=3600).contains(&self.interval) {
            e.push("interval must be 1-3600 (seconds)".into());
        }
        if !(1..=1000).contains(&self.up_after) || !(1..=1000).contains(&self.down_after) || self.restart_after > 1000 {
            e.push("up_after and down_after must be 1-1000, restart_after 0-1000".into());
        }
        e
    }
}

/// Whether `s` can name a stack: the rule of casebmc's service names (so
/// that its state shows there), beginning with a letter or digit (names
/// beginning with `_` are templates).
pub fn is_stack_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// A template's name: `_` and a stack name.
pub fn is_template_name(s: &str) -> bool {
    s.strip_prefix('_').is_some_and(is_stack_name)
}

pub fn is_user_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=32).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

pub fn is_unit_name(s: &str) -> bool {
    let Some((base, suffix)) = s.rsplit_once('.') else { return false };
    UNIT_SUFFIXES.contains(&suffix)
        && !base.is_empty()
        && !base.starts_with('-')
        && s.len() <= 255
        && base.bytes().all(|b| b.is_ascii_alphanumeric() || b":_.@-".contains(&b))
}

/// `HH:MM` as hours and minutes.
pub fn hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// `schedule` as systemd's `OnCalendar=`: `HH:MM` is every day at that
/// time; anything else is taken as a calendar event (`Mon *-*-* 03:00`).
pub fn on_calendar(s: &str) -> String {
    match hhmm(s.trim()) {
        Some((h, m)) => format!("*-*-* {:02}:{:02}:00", h, m),
        None => s.trim().to_string(),
    }
}

fn is_calendar(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b" *:,./~-".contains(&b))
}

#[derive(Debug, Clone)]
pub struct Stack {
    pub name: String,
    pub dir: PathBuf,
    pub spec: Spec,
}

impl Stack {
    /// An installed stack.
    pub fn load(paths: &Paths, name: &str) -> Result<Stack, String> {
        if !is_stack_name(name) {
            return Err(format!("`{}` is not a stack name (1-32 of a-z, 0-9, _ and -, beginning with a letter or digit)", name));
        }
        let dir = paths.stack(name);
        if !dir.join(FILE).is_file() {
            return Err(format!("no stack `{}` ({} is missing)", name, dir.join(FILE).display()));
        }
        Stack::from_dir(name, &dir)
    }

    /// The stack in `dir`, named `name`, if its `stack.toml` is right.
    pub fn from_dir(name: &str, dir: &Path) -> Result<Stack, String> {
        let path = dir.join(FILE);
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let spec = Spec::parse(&text).map_err(|e| format!("{}: {}", path.display(), e))?;
        let p = spec.problems(dir);
        if !p.is_empty() {
            return Err(format!("{}: {}", path.display(), p.join("; ")));
        }
        Ok(Stack { name: name.into(), dir: dir.into(), spec })
    }

    pub fn mode(&self) -> Mode {
        self.spec.mode()
    }

    /// What the OLED shows.
    pub fn label(&self) -> &str {
        if self.spec.label.is_empty() {
            &self.name
        } else {
            &self.spec.label
        }
    }

    /// The environment of the stack's commands.
    pub fn env(&self, paths: &Paths, c: &mut Command) {
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
        c.env("PATH", format!("{}:{}", self.dir.join("bin").display(), path))
            .env("STACK", &self.name)
            .env("STACK_DIR", &self.dir)
            .env("SECRETS_DIR", paths.secrets(&self.name))
            .env("STATE_DIR", paths.data(&self.name))
            .env("ENV_FILE", paths.env_file(&self.name))
            .env("STACK_USER", self.spec.user.as_deref().unwrap_or("root"));
        if self.dir.is_dir() {
            c.current_dir(&self.dir);
        }
    }

    /// `sh -c <script>` in the stack's environment.
    pub fn sh(&self, paths: &Paths, script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        self.env(paths, &mut c);
        c
    }
}

/// Every installed stack, by name.
pub fn names(paths: &Paths) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(paths.stacks())
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .filter(|n| is_stack_name(n) && paths.stack(n).join(FILE).is_file())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problems(toml: &str, compose: bool) -> Vec<String> {
        let d = tempfile::tempdir().unwrap();
        if compose {
            std::fs::write(d.path().join("compose.yaml"), "services: {}\n").unwrap();
        }
        match Spec::parse(toml) {
            Ok(s) => s.problems(d.path()),
            Err(e) => vec![e],
        }
    }

    #[test]
    fn modes_and_defaults() {
        let s = Spec::parse("kind = \"compose\"\n").unwrap();
        assert_eq!((s.mode(), s.interval, s.up_after, s.down_after, s.restart_after, s.critical), (Mode::Compose, 10, 3, 2, 0, false));
        assert_eq!(Spec::parse("kind = \"local\"\nexec = \"x\"").unwrap().mode(), Mode::Exec);
        assert_eq!(Spec::parse("kind = \"local\"\nexec = \"x\"\nschedule = \"04:00\"").unwrap().mode(), Mode::Schedule);
        assert_eq!(Spec::parse("kind = \"local\"\nunit = \"a.service\"").unwrap().mode(), Mode::Unit);
        assert!(Spec::parse("kind = \"local\"\nexec = \"x\"\nfoo = 1").unwrap_err().contains("foo"));
        assert!(Spec::parse("kind = \"docker\"").is_err());
        assert!(Spec::parse("description = \"x\"").unwrap_err().contains("kind"));
    }

    #[test]
    fn rules() {
        assert!(problems("kind = \"compose\"", true).is_empty());
        assert_eq!(problems("kind = \"compose\"", false), ["kind = \"compose\" needs a compose.yaml"]);
        assert_eq!(problems("kind = \"compose\"\nuser = \"pi\"", true), ["user is only for kind = \"local\""]);
        assert_eq!(problems("kind = \"local\"", false), ["kind = \"local\" needs exec or unit"]);
        assert_eq!(problems("kind = \"local\"\nexec = \"a\"\nunit = \"b.service\"", false), ["exec and unit cannot both be set"]);
        assert_eq!(problems("kind = \"local\"\nunit = \"b.service\"\nschedule = \"04:00\"", false).len(), 1);
        assert!(problems("kind = \"local\"\nunit = \"rex.socket\"\nuser = \"pi\"\ncritical = true", false).is_empty());
        assert_eq!(problems("kind = \"local\"\nunit = \"rex\"", false).len(), 1);
        assert_eq!(problems("kind = \"local\"\nunit = \"casebmc-server-stack@x.service\"", false).len(), 1);
        assert_eq!(problems("kind = \"local\"\nexec = \"a\"\nuser = \"Bad\"", false).len(), 1);
        assert_eq!(problems("kind = \"local\"\nexec = \" \"", false), ["exec is empty"]);
        assert!(problems("kind = \"local\"\nexec = \"a\"\nschedule = \"Mon *-*-* 03:00\"", false).is_empty());
        assert_eq!(problems("kind = \"local\"\nexec = \"a\"\nschedule = \"04:00; rm\"", false).len(), 1);
        assert_eq!(problems("kind = \"local\"\nexec = \"a\"\nschedule = \"04:00\"\nreload = \"r\"\nrestart_after = 2", false).len(), 2);
        assert_eq!(problems("kind = \"compose\"\ndescription = \"a\\nb\"\ninterval = 0\nup_after = 0", true).len(), 3);
    }

    #[test]
    fn names_and_times() {
        assert!(is_stack_name("adguardhome") && is_stack_name("os-update") && is_stack_name("1a"));
        assert!(!is_stack_name("_template") && !is_stack_name("-x") && !is_stack_name("A") && !is_stack_name(""));
        assert!(is_template_name("_template-compose") && !is_template_name("x"));
        assert!(is_unit_name("tailscaled.service") && is_unit_name("rex.socket") && is_unit_name("a@b.service"));
        assert!(!is_unit_name("a b.service") && !is_unit_name(".service") && !is_unit_name("a.exe"));
        assert_eq!(on_calendar("04:00"), "*-*-* 04:00:00");
        assert_eq!(on_calendar(" Mon 03:00 "), "Mon 03:00");
        assert_eq!(hhmm("24:00"), None);
        assert_eq!(hhmm("+1:00"), None);
        assert_eq!(hhmm("23:59"), Some((23, 59)));
    }

    #[test]
    fn stacks_are_directories_with_a_stack_toml() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::under(d.path());
        for (n, f) in [("dns", true), ("_template-local", true), ("empty", false), ("Bad", true)] {
            std::fs::create_dir_all(p.stack(n)).unwrap();
            if f {
                std::fs::write(p.stack(n).join(FILE), "kind = \"local\"\nexec = \"x\"\n").unwrap();
            }
        }
        assert_eq!(names(&p), ["dns"]);
        let s = Stack::load(&p, "dns").unwrap();
        assert_eq!((s.mode(), s.label()), (Mode::Exec, "dns"));
        assert!(Stack::load(&p, "empty").unwrap_err().contains("missing"));
        assert!(Stack::load(&p, "../dns").unwrap_err().contains("not a stack name"));
        // The environment of its commands.
        let out = std::process::Command::output(&mut s.sh(&p, "echo \"$STACK $SECRETS_DIR $(pwd)\"; command -v x || true")).unwrap();
        let dir = std::fs::canonicalize(p.stack("dns")).unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.starts_with(&format!("dns {} {}\n", p.secrets("dns").display(), dir.display())), "{}", text);
    }
}
