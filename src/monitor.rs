//! The monitor of one stack (`casebmc-server-monitor@<name>.service`):
//! checks the stack, runs `on_up` / `on_down` when its state changes, runs
//! `info`, and writes the state where casebmc reads it ([`crate::state`]).
//!
//! States: `starting` (just started, no verdict yet), `up`, `down`,
//! `stopping` (the monitor is ending) and `stopped` (ended with the stack).
//!
//! - At start the stack counts as down: `on_down` runs once (until it
//!   succeeds), so the safe side holds until checks say otherwise.
//! - `up_after` passing checks in a row make it up and run `on_up`.
//! - `down_after` failing checks in a row make it down and run `on_down`
//!   (retried at the next check when it fails).
//! - Compose: a container of the stack exiting, stopped, running out of
//!   memory or paused makes it down at once ([`docker::STOP_EVENTS`]).
//! - When the monitor ends (the stack stopping, shutdown, or the monitor
//!   failing), `on_down` runs. The state left is `stopped` when the stack
//!   was stopped, `down` when the monitor or the stack failed.
//! - The one exception is a restart of the monitor alone (`systemctl
//!   restart`, a package upgrade, `install` with new settings) while the
//!   stack keeps running and the state is `up`: the old monitor hands over
//!   without `on_down`, and the new one, started within `HANDOVER_WINDOW`,
//!   begins `up`.
//!
//! The check is `check` when set, else by mode: compose, every container
//! running (and healthy, if it has a health check); exec and unit, the
//! unit active; schedule, the last run succeeded.
//!
//! After each check the monitor runs `info`, when set, and puts what it
//! prints (`key=value` lines, see [`parse_values`]) in the state as
//! `values`, for casebmc's OLED pages. A failing `info` leaves no values.

use crate::docker::{self, Container};
use crate::paths::Paths;
use crate::stack::{Mode, Spec, Stack};
use crate::state::{self, State};
use crate::systemd::{self, Target};
use crate::units;
use crate::util::{local_minute, run_captured, unix_secs, Outcome};
use serde_json::{json, Map, Value};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const HOOK_TIMEOUT: Duration = Duration::from_secs(90);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const INFO_TIMEOUT: Duration = Duration::from_secs(15);
const DOCKER_TIMEOUT: Duration = Duration::from_secs(15);
/// How long `on_down` may take, all tries together, when the monitor stops
/// (the unit's `TimeoutStopSec` is 2 min: above this and the questions to
/// systemd before it, 10 s each at most).
const STOP_BUDGET: Duration = Duration::from_secs(60);
/// How long after a handover a new monitor may take it over.
pub const HANDOVER_WINDOW: u64 = 120;
/// At most this many values from `info` (the first are kept).
pub const MAX_VALUES: usize = 16;
/// Longer text values are cut.
pub const MAX_VALUE_CHARS: usize = 64;

/// How long casebmc keeps a state fresh: the longest gap between two
/// writes (two intervals, a check, `info` and a hook), plus a margin.
pub fn stale_after(spec: &Spec) -> u64 {
    2 * spec.interval + (CHECK_TIMEOUT + INFO_TIMEOUT + HOOK_TIMEOUT).as_secs() + 30
}

/// The result of one check.
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    Pass(String),
    Fail(String),
    /// Neither: a health check is still starting.
    Wait(String),
}

/// The default check of a compose stack.
pub fn judge_containers(list: &[Container]) -> Check {
    if list.is_empty() {
        return Check::Fail("no containers".into());
    }
    let bad: Vec<String> = list
        .iter()
        .filter(|c| c.state != "running" || c.status.contains("(unhealthy)"))
        .map(|c| format!("{}={}", c.name, c.state))
        .collect();
    if !bad.is_empty() {
        return Check::Fail(bad.join(", "));
    }
    let starting: Vec<&str> = list.iter().filter(|c| c.status.contains("(health: starting)")).map(|c| c.name.as_str()).collect();
    if !starting.is_empty() {
        return Check::Wait(format!("waiting for health checks: {}", starting.join(", ")));
    }
    Check::Pass(if list.len() == 1 { "1 container running".into() } else { format!("{} containers running", list.len()) })
}

/// The default check of an exec or unit stack, from the unit's
/// `ActiveState` and `SubState`. A unit waiting to be restarted after
/// failing (`auto-restart`) is down, though systemd calls it activating; an
/// exec stack (`Type=exec`) is active as soon as its program runs, so
/// activating is only a wait while `before_start` runs.
pub fn judge_unit(unit: &str, exec: bool, active: &str, sub: &str) -> Check {
    match (active, sub) {
        ("active" | "reloading", _) => Check::Pass(format!("{} active", unit)),
        ("activating", s) if s.starts_with("auto-restart") => Check::Fail(format!("{} failed, restarting", unit)),
        ("activating", s) if !exec || s == "start-pre" => Check::Wait(format!("{} starting", unit)),
        ("", _) => Check::Fail(format!("{}: no state", unit)),
        (a, s) => Check::Fail(format!("{} {} ({})", unit, a, s)),
    }
}

/// The default check of a schedule, from its `last-run.json`.
pub fn judge_last_run(last: Option<&Value>) -> Check {
    let Some(v) = last else { return Check::Pass("not run yet".into()) };
    let when = v["time"].as_u64().map(local_minute).unwrap_or_else(|| "?".into());
    if v["ok"].as_bool() == Some(true) {
        Check::Pass(format!("ran {}", when))
    } else {
        Check::Fail(format!("failed {}: {}", when, v["result"].as_str().unwrap_or("?")))
    }
}

/// Whether `k` can name a value: 1-32 of `a-z`, `0-9`, `_`.
pub fn is_value_key(k: &str) -> bool {
    (1..=32).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Reads what `info` printed: one `key=value` per line. A value is a number
/// when it reads back the same as one (`12`, `-3.5`; not `007` or `1.10`,
/// which stay text), anything else text (control characters become spaces,
/// at most `MAX_VALUE_CHARS`). Empty lines and lines starting with `#` are
/// passed over; a key seen again keeps its first value. Returns the values
/// and the lines that were not `key=value`.
pub fn parse_values(out: &str) -> (Map<String, Value>, Vec<String>) {
    let mut values = Map::new();
    let mut skipped = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=').filter(|(k, _)| is_value_key(k.trim())) else {
            skipped.push(line.chars().take(40).collect());
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if values.contains_key(k) || values.len() >= MAX_VALUES {
            continue;
        }
        let number = match (v.parse::<i64>(), v.parse::<f64>()) {
            (Ok(i), _) if i.to_string() == v => Some(json!(i)),
            (_, Ok(f)) if f.is_finite() && f.to_string() == v => Some(json!(f)),
            _ => None,
        };
        let value = number
            .unwrap_or_else(|| json!(v.chars().map(|c| if c.is_control() { ' ' } else { c }).take(MAX_VALUE_CHARS).collect::<String>()));
        values.insert(k.to_string(), value);
    }
    (values, skipped)
}

/// What the monitor knows, without the commands it runs (tested alone).
#[derive(Debug, Clone)]
pub struct Tracker {
    pub state: State,
    pub since: u64,
    pub ok: u32,
    pub ng: u32,
    /// The last check's message, or what went wrong.
    pub detail: String,
    /// Down only as the safe side at start: shown as `starting` until a
    /// verdict.
    pub initial: bool,
    /// Set by a monitor that ended handing over to the next one (the time).
    pub handover: Option<u64>,
    /// What `info` gave at the last check.
    pub values: Map<String, Value>,
}

impl Tracker {
    pub fn new(now: u64) -> Tracker {
        Tracker {
            state: State::Starting,
            since: now,
            ok: 0,
            ng: 0,
            detail: String::new(),
            initial: true,
            handover: None,
            values: Map::new(),
        }
    }

    /// Begins from the state a previous monitor handed over, if it did so
    /// `up` within `HANDOVER_WINDOW` of `now`.
    pub fn take_over(&mut self, prev: &Value, now: u64) -> bool {
        let at = prev["handover"].as_u64();
        let fresh = at.is_some_and(|t| t <= now && now - t <= HANDOVER_WINDOW);
        if !fresh || prev["state"].as_str() != Some("up") {
            return false;
        }
        self.state = State::Up;
        self.initial = false;
        self.since = prev["since"].as_u64().unwrap_or(now);
        self.detail = "taken over from the previous monitor".into();
        true
    }

    pub fn reported(&self) -> State {
        if self.initial && self.state == State::Down {
            State::Starting
        } else {
            self.state
        }
    }

    /// Takes a check's result; returns the state to move to and whether to
    /// restart the stack.
    pub fn checked(&mut self, c: Check, spec: &Spec) -> (Option<State>, bool) {
        match c {
            Check::Pass(m) => {
                self.ok += 1;
                self.ng = 0;
                self.detail = m;
            }
            Check::Fail(m) => {
                self.ok = 0;
                self.ng += 1;
                self.detail = m;
            }
            // Not a pass: up takes passes without a break.
            Check::Wait(m) => {
                self.ok = 0;
                self.detail = m;
            }
        }
        if self.ng >= spec.down_after {
            self.initial = false;
        }
        let to = if self.ok >= spec.up_after && self.state != State::Up {
            Some(State::Up)
        } else if self.ng >= spec.down_after && self.state != State::Down {
            Some(State::Down)
        } else {
            None
        };
        let restart = spec.restart_after > 0 && self.ng > 0 && self.ng.is_multiple_of(spec.restart_after);
        (to, restart)
    }

    /// Takes a stop event of a container (`<action> <container>`); returns
    /// `Down` unless already down.
    pub fn event(&mut self, ev: &str) -> Option<State> {
        self.ok = 0;
        self.initial = false;
        self.detail = format!("event: {}", ev);
        (self.state != State::Down).then_some(State::Down)
    }

    /// After the command of a move ran: the move holds only if it succeeded.
    pub fn moved(&mut self, to: State, hook_ok: bool, now: u64) {
        self.initial = false;
        if hook_ok {
            self.state = to;
            self.since = now;
        }
    }

    pub fn to_json(&self, name: &str, label: &str, stale_after: u64, now: u64) -> Value {
        let mut v = json!({
            "stack": name,
            "label": label,
            "state": self.reported().name(),
            "since": self.since,
            "checked": now,
            "stale_after": stale_after,
            "ok": self.ok,
            "ng": self.ng,
            "detail": self.detail,
        });
        if let Some(t) = self.handover {
            v["handover"] = json!(t);
        }
        if !self.values.is_empty() {
            v["values"] = Value::Object(self.values.clone());
        }
        v
    }
}

/// One stack's monitor at work.
struct Monitor<'a> {
    paths: &'a Paths,
    stack: &'a Stack,
    target: Target,
    t: Tracker,
    /// The last problem with `info` written to the log (written once).
    info_note: String,
    /// When `info` last ran.
    info_ran: Option<Instant>,
}

impl Monitor<'_> {
    fn new<'a>(paths: &'a Paths, stack: &'a Stack, t: Tracker) -> Monitor<'a> {
        Monitor { paths, stack, target: units::main_target(stack), t, info_note: String::new(), info_ran: None }
    }

    fn save(&self) {
        let body = self.t.to_json(&self.stack.name, self.stack.label(), stale_after(&self.stack.spec), unix_secs());
        state::write(self.paths, &self.stack.name, &body);
    }

    fn sh(&self, script: &str, timeout: Duration) -> Outcome {
        run_captured(self.stack.sh(self.paths, script), timeout)
    }

    /// Runs `on_up` or `on_down`; nothing set counts as success. `Err` holds
    /// what went wrong, for `detail`.
    fn hook(&self, up: bool, timeout: Duration) -> Result<(), String> {
        let (key, script) = if up { ("on_up", &self.stack.spec.on_up) } else { ("on_down", &self.stack.spec.on_down) };
        let Some(script) = script else { return Ok(()) };
        let o = self.sh(script, timeout);
        println!("{}: {} ({})", key, if o.ok { "done" } else { "failed" }, o.message);
        if o.ok {
            Ok(())
        } else {
            Err(format!("{} failed: {}", key, o.message))
        }
    }

    fn go(&mut self, to: State, reason: &str) {
        if to == self.t.state {
            return;
        }
        println!("{} -> {}: {}", self.t.state.name(), to.name(), reason);
        let r = self.hook(to == State::Up, HOOK_TIMEOUT);
        self.t.moved(to, r.is_ok(), unix_secs());
        // The values from before the change are stale: refresh them now.
        self.info_ran = None;
        if let Err(e) = r {
            self.t.detail = e;
        }
        self.save();
    }

    fn check(&self) -> Check {
        if let Some(check) = &self.stack.spec.check {
            let o = self.sh(check, CHECK_TIMEOUT);
            return if o.ok { Check::Pass(o.message) } else { Check::Fail(o.message) };
        }
        match self.stack.mode() {
            Mode::Compose => match docker::containers(&self.stack.name, DOCKER_TIMEOUT) {
                Ok(list) => judge_containers(&list),
                Err(e) => Check::Fail(e),
            },
            m @ (Mode::Exec | Mode::Unit) => {
                let (active, sub) = self.target.states();
                judge_unit(self.target.unit(), m == Mode::Exec, &active, &sub)
            }
            Mode::Schedule => judge_last_run(state::read_json(&self.paths.last_run(&self.stack.name)).as_ref()),
        }
    }

    /// Runs `info` (at most every `info_interval`) and keeps its values
    /// (none when it fails).
    fn info(&mut self) {
        let Some(info) = &self.stack.spec.info else { return };
        let every = Duration::from_secs(self.stack.spec.info_interval);
        if self.info_ran.is_some_and(|t| t.elapsed() < every) {
            return;
        }
        let o = self.sh(info, INFO_TIMEOUT);
        // A failure is tried again at the next check.
        self.info_ran = o.ok.then(Instant::now);
        let (values, skipped) = if o.ok { parse_values(&o.stdout) } else { (Map::new(), Vec::new()) };
        let note = if !o.ok {
            format!("info failed: {}", o.message)
        } else if !skipped.is_empty() {
            format!("info: not key=value, passed over: {}", skipped.join(" | "))
        } else {
            String::new()
        };
        if note != self.info_note && !note.is_empty() {
            println!("{}", note);
        }
        self.info_note = note;
        self.t.values = values;
    }
}

/// Feeds the stack's container stop events into `tx`, connecting to Docker
/// again when the stream ends.
fn watch_events(project: String, tx: mpsc::Sender<String>) {
    let mut said = false;
    loop {
        let mut gone = false;
        let r = docker::watch(&project, |ev| {
            gone = tx.send(ev).is_err();
            !gone
        });
        if gone {
            return;
        }
        if let Err(e) = r {
            if !said {
                println!("cannot read Docker's events: {}", e);
                said = true;
            }
        } else {
            said = false;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Loads the stack; when its `stack.toml` no longer loads, the state says
/// so (for good, see [`crate::state`]).
fn load(paths: &Paths, name: &str) -> Result<Stack, String> {
    Stack::load(paths, name).inspect_err(|e| state::write_down(paths, name, e))
}

/// `ExecStart` of the monitor's unit. Runs until stopped.
pub fn run(paths: &Paths, name: &str) -> Result<(), String> {
    let stack = load(paths, name)?;
    let mut m = Monitor::new(paths, &stack, Tracker::new(unix_secs()));
    let interval = Duration::from_secs(stack.spec.interval);
    println!(
        "monitoring {} ({}): {}, every {} s",
        name,
        stack.mode().word(),
        stack.spec.check.as_deref().unwrap_or("the default check"),
        stack.spec.interval
    );
    let prev = state::read(paths, name).unwrap_or(Value::Null);
    if m.t.take_over(&prev, unix_secs()) {
        println!("taken over from the previous monitor: up, no on_down");
        m.save();
    } else {
        m.save();
        // Down to begin with: the safe side.
        while let Err(e) = m.hook(false, HOOK_TIMEOUT) {
            m.t.detail = e;
            m.save();
            std::thread::sleep(interval);
        }
        m.t.state = State::Down;
        m.save();
    }
    let (tx, rx) = mpsc::channel();
    if stack.mode() == Mode::Compose {
        let project = stack.name.clone();
        std::thread::spawn(move || watch_events(project, tx));
    } else {
        drop(tx);
    }
    let mut next_check = Instant::now();
    loop {
        match rx.recv_timeout(next_check.saturating_duration_since(Instant::now())) {
            Ok(ev) => {
                if let Some(to) = m.t.event(&ev) {
                    println!("container event: {}", ev);
                    let reason = m.t.detail.clone();
                    m.go(to, &reason);
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(next_check.saturating_duration_since(Instant::now())),
        }
        next_check = Instant::now() + interval;
        let c = m.check();
        m.info();
        let (to, restart) = m.t.checked(c, &stack.spec);
        if let Some(to) = to {
            let reason = m.t.detail.clone();
            m.go(to, &reason);
        }
        if restart {
            println!("{} failed checks in a row: restarting {}", m.t.ng, m.target.describe());
            if let Err(e) = m.target.restart_no_wait() {
                println!("cannot restart {}: {}", m.target.describe(), e);
            }
        }
        m.save();
    }
}

/// Why the monitor ended, and the state to leave: `stopped` when the stack
/// was stopped (or the host shuts down), `down` when the monitor itself or
/// the stack failed. systemd passes `SERVICE_RESULT` to `ExecStopPost`.
fn end_reason(target: &Target) -> (State, String) {
    let result = std::env::var("SERVICE_RESULT").unwrap_or_else(|_| "success".into());
    if result != "success" {
        return (State::Down, format!("the monitor failed ({})", result));
    }
    match target.result() {
        Err(e) => (State::Down, format!("cannot read the stack's state ({})", e)),
        Ok(r) if r == "success" || r.is_empty() => (State::Stopped, "stopped".into()),
        Ok(r) => (State::Down, format!("{} failed ({})", target.unit(), r)),
    }
}

/// Whether the monitor ends only to start again while its stack keeps
/// running: `jobs` are systemd's queued jobs (unit, type), `main_state`
/// the main unit's `ActiveState`.
pub fn restarting_alone(jobs: &[(String, String)], monitor_unit: &str, main_unit: &str, main_state: &str) -> bool {
    if jobs.iter().any(|(u, _)| u == main_unit) {
        return false;
    }
    let restart = jobs.iter().any(|(u, t)| u == monitor_unit && matches!(t.as_str(), "restart" | "try-restart" | "reload-or-restart"));
    restart && main_state == "active"
}

/// Asks systemd whether this stop is a restart of the monitor alone (see
/// `restarting_alone`); any doubt counts as no.
fn handing_over(name: &str, target: &Target) -> bool {
    if std::env::var("SERVICE_RESULT").map_or(true, |r| r != "success") {
        return false;
    }
    let Ok(jobs) = systemd::jobs() else { return false };
    restarting_alone(&jobs, &units::monitor_unit(name), target.unit(), &target.active_state())
}

/// `ExecStopPost` of the monitor's unit: runs `on_down` (tried again every
/// 5 s within `STOP_BUDGET`), except when handing over `up` to the next
/// monitor.
pub fn stop(paths: &Paths, name: &str) -> Result<(), String> {
    let stack = load(paths, name)?;
    let target = units::main_target(&stack);
    let prev = state::read(paths, name);
    let now = unix_secs();
    if prev.as_ref().and_then(|v| v["state"].as_str()) == Some("up") && handing_over(name, &target) {
        let mut t = Tracker::new(now);
        t.state = State::Up;
        t.initial = false;
        t.since = prev.as_ref().and_then(|v| v["since"].as_u64()).unwrap_or(now);
        t.detail = "the monitor is restarting; the stack keeps running".into();
        t.handover = Some(now);
        Monitor::new(paths, &stack, t).save();
        println!("handing over to the next monitor: up, no on_down");
        return Ok(());
    }
    let mut m = Monitor::new(paths, &stack, Tracker::new(now));
    m.t.initial = false;
    m.t.state = State::Stopping;
    m.t.detail = "the monitor is stopping".into();
    m.save();
    let (end, why) = end_reason(&target);
    let deadline = Instant::now() + STOP_BUDGET;
    let failed = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match m.hook(false, left.min(HOOK_TIMEOUT)) {
            Ok(()) => {
                m.t.state = end;
                m.t.detail = why;
                m.save();
                return Ok(());
            }
            Err(e) if deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(6) => break e,
            Err(_) => std::thread::sleep(Duration::from_secs(5)),
        }
    };
    m.t.state = State::Down;
    m.t.detail = format!("{} ({})", why, failed);
    m.save();
    Err(format!("on_down of {} failed", name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(toml: &str) -> Spec {
        Spec::parse(&format!("kind = \"local\"\nexec = \"x\"\n{}", toml)).unwrap()
    }

    fn c(name: &str, state: &str, status: &str) -> Container {
        Container { name: name.into(), state: state.into(), status: status.into() }
    }

    #[test]
    fn default_checks() {
        assert_eq!(judge_containers(&[]), Check::Fail("no containers".into()));
        assert_eq!(
            judge_containers(&[c("a", "running", "Up 2 hours"), c("b", "running", "Up 1 hour (healthy)")]),
            Check::Pass("2 containers running".into())
        );
        assert_eq!(
            judge_containers(&[c("a", "exited", "Exited (1)"), c("b", "running", "Up (unhealthy)")]),
            Check::Fail("a=exited, b=running".into())
        );
        assert!(matches!(judge_containers(&[c("a", "running", "Up 3 seconds (health: starting)")]), Check::Wait(_)));
        assert_eq!(judge_unit("x.service", true, "active", "running"), Check::Pass("x.service active".into()));
        assert!(matches!(judge_unit("x.service", false, "activating", "start"), Check::Wait(_)));
        assert!(matches!(judge_unit("x.service", true, "activating", "start-pre"), Check::Wait(_)));
        // Failing and waiting to be restarted is down, whatever the mode.
        assert!(matches!(judge_unit("x.service", false, "activating", "auto-restart"), Check::Fail(_)));
        assert!(matches!(judge_unit("x.service", true, "activating", "start"), Check::Fail(_)));
        assert_eq!(judge_unit("x.service", true, "failed", "failed"), Check::Fail("x.service failed (failed)".into()));
        assert_eq!(judge_last_run(None), Check::Pass("not run yet".into()));
        assert!(matches!(judge_last_run(Some(&json!({"time": 1, "ok": true}))), Check::Pass(m) if m.starts_with("ran ")));
        assert!(
            matches!(judge_last_run(Some(&json!({"time": 1, "ok": false, "result": "exit-code"}))), Check::Fail(m) if m.ends_with(": exit-code"))
        );
    }

    #[test]
    fn up_and_down_take_runs_of_checks() {
        let spec = spec("");
        let mut t = Tracker::new(0);
        t.state = State::Down;
        assert_eq!(t.reported(), State::Starting);
        let pass = || Check::Pass("ok".into());
        let fail = || Check::Fail("bad".into());
        assert_eq!(t.checked(pass(), &spec), (None, false));
        // A wait (a health check still starting) breaks the run of passes.
        assert_eq!(t.checked(Check::Wait("w".into()), &spec), (None, false));
        assert_eq!(t.checked(pass(), &spec), (None, false));
        assert_eq!(t.checked(pass(), &spec), (None, false));
        assert_eq!(t.checked(pass(), &spec), (Some(State::Up), false));
        t.moved(State::Up, true, 5);
        assert_eq!((t.reported(), t.since), (State::Up, 5));
        assert_eq!(t.checked(fail(), &spec), (None, false));
        assert_eq!(t.checked(fail(), &spec), (Some(State::Down), false));
        // on_down failed: still up, and tried again at the next check.
        t.moved(State::Down, false, 9);
        assert_eq!(t.state, State::Up);
        assert_eq!(t.checked(fail(), &spec), (Some(State::Down), false));
    }

    #[test]
    fn events_and_restarts() {
        let spec = spec("restart_after = 2");
        let mut t = Tracker::new(0);
        t.state = State::Up;
        assert_eq!(t.event("die web-1"), Some(State::Down));
        assert_eq!(t.detail, "event: die web-1");
        t.moved(State::Down, true, 1);
        assert_eq!(t.event("stop web-1"), None);
        let fail = || Check::Fail("bad".into());
        assert_eq!(t.checked(fail(), &spec), (None, false));
        assert_eq!(t.checked(fail(), &spec), (None, true));
        assert_eq!(t.checked(fail(), &spec), (None, false));
        assert_eq!(t.checked(fail(), &spec), (None, true));
    }

    #[test]
    fn states_and_hooks() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        std::fs::create_dir_all(paths.stack("web")).unwrap();
        std::fs::write(
            paths.stack("web").join("stack.toml"),
            "kind = \"local\"\nexec = \"x\"\nlabel = \"W\"\ninterval = 300\non_down = \"test \\\"$STACK\\\" = web\"\non_up = \"echo no; exit 1\"\n",
        )
        .unwrap();
        let s = Stack::load(&paths, "web").unwrap();
        let mut m = Monitor::new(&paths, &s, Tracker::new(100));
        m.save();
        assert_eq!(state::word(&paths, "web"), "starting");
        let v = state::read(&paths, "web").unwrap();
        assert_eq!((v["label"].as_str(), v["stale_after"].as_u64()), (Some("W"), Some(765)));
        assert!(m.hook(false, HOOK_TIMEOUT).is_ok());
        assert_eq!(m.hook(true, HOOK_TIMEOUT), Err("on_up failed: no".into()));
        // A failing on_up shows in detail, and the state stays.
        m.t.state = State::Down;
        m.go(State::Up, "checks passed");
        assert_eq!((m.t.state, m.t.detail.as_str()), (State::Down, "on_up failed: no"));
        assert_eq!(stale_after(&spec("")), 2 * 10 + 165);
        // A stack.toml that no longer loads leaves a state saying so.
        std::fs::write(paths.stack("web").join("stack.toml"), "kind = \"nope\"\n").unwrap();
        assert!(load(&paths, "web").is_err());
        assert_eq!(state::word(&paths, "web"), "down");
    }

    #[test]
    fn info_values() {
        let (v, skipped) = parse_values(
            "queries=1234\nratio = 12.5\n# a comment\n\nneg=-3\nversion=1.2.3\nip=100.64.0.1\nname=AdGuard\tHome\nempty=\n\
             queries=9\nBad=1\nno value here\nbig=1e400\nplus=+5\nid=007\nv=1.10\n",
        );
        assert_eq!(v["queries"], json!(1234));
        assert_eq!(v["ratio"], json!(12.5));
        assert_eq!(v["neg"], json!(-3));
        assert_eq!(v["version"], json!("1.2.3"));
        assert_eq!(v["ip"], json!("100.64.0.1"));
        assert_eq!(v["name"], json!("AdGuard Home"));
        assert_eq!(v["empty"], json!(""));
        assert_eq!(v["big"], json!("1e400"));
        assert_eq!(v["plus"], json!("+5"));
        assert_eq!(v["id"], json!("007"));
        assert_eq!(v["v"], json!("1.10"));
        assert_eq!(skipped, ["Bad=1", "no value here"]);
        let many: String = (0..40).map(|i| format!("k{}={}\n", i, "x".repeat(200))).collect();
        let (v, _) = parse_values(&many);
        assert_eq!(v.len(), MAX_VALUES);
        assert_eq!(v["k0"].as_str().unwrap().len(), MAX_VALUE_CHARS);
        assert!(!is_value_key("") && !is_value_key(&"a".repeat(33)) && !is_value_key("a.b") && is_value_key("rx_2"));

        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        std::fs::create_dir_all(paths.stack("web")).unwrap();
        let toml = "kind = \"local\"\nexec = \"x\"\ninfo = \"echo stack=$STACK; echo n=3\"\n";
        std::fs::write(paths.stack("web").join("stack.toml"), toml).unwrap();
        let mut s = Stack::load(&paths, "web").unwrap();
        let mut m = Monitor::new(&paths, &s, Tracker::new(100));
        m.info();
        m.save();
        assert_eq!(state::read(&paths, "web").unwrap()["values"], json!({"stack": "web", "n": 3}));
        let note = m.info_note.clone();
        assert!(note.is_empty());
        s.spec.info = Some("echo n=4; exit 1".into());
        let mut m = Monitor::new(&paths, &s, Tracker::new(100));
        m.info();
        m.save();
        assert!(state::read(&paths, "web").unwrap().get("values").is_none(), "a failing info leaves no values");
        assert!(m.info_note.starts_with("info failed"));
        assert!(m.info_ran.is_none(), "a failure is tried again at the next check");

        // info_interval: a success holds the values until it has passed;
        // a change of state has info run at the next check.
        let out = d.path().join("info.out");
        std::fs::write(&out, "n=5\n").unwrap();
        s.spec.info = Some(format!("cat {}", out.display()));
        s.spec.info_interval = 3600;
        let mut m = Monitor::new(&paths, &s, Tracker::new(100));
        m.info();
        assert_eq!(m.t.values["n"], json!(5));
        std::fs::write(&out, "n=6\n").unwrap();
        m.info();
        assert_eq!(m.t.values["n"], json!(5), "not run again within info_interval");
        let to = if m.t.state == State::Up { State::Down } else { State::Up };
        m.go(to, "test");
        m.info();
        assert_eq!(m.t.values["n"], json!(6), "run again after a change of state");
    }

    #[test]
    fn handover_only_on_a_restart_of_the_monitor_alone() {
        let (mon, stack) = ("casebmc-server-monitor@web.service", "casebmc-server-stack@web.service");
        let jobs = |list: &[(&str, &str)]| list.iter().map(|(u, t)| (u.to_string(), t.to_string())).collect::<Vec<_>>();
        let restart = (mon, "restart");
        assert!(restarting_alone(&jobs(&[restart]), mon, stack, "active"));
        assert!(restarting_alone(&jobs(&[(mon, "try-restart")]), mon, stack, "active"));
        // Stopped (the stack stopping, shutdown), or no job seen: on_down.
        assert!(!restarting_alone(&jobs(&[(mon, "stop")]), mon, stack, "active"));
        assert!(!restarting_alone(&[], mon, stack, "active"));
        // The stack has a job of its own (restart, stop) or is not active.
        assert!(!restarting_alone(&jobs(&[restart, (stack, "restart")]), mon, stack, "active"));
        assert!(!restarting_alone(&jobs(&[restart]), mon, stack, "deactivating"));
        // Another stack's jobs do not count.
        assert!(restarting_alone(&jobs(&[restart, ("casebmc-server-stack@db.service", "stop")]), mon, stack, "active"));
        assert!(!restarting_alone(&jobs(&[("casebmc-server-monitor@webx.service", "restart")]), mon, stack, "active"));
    }

    #[test]
    fn take_over_needs_a_fresh_up_handover() {
        let mut t = Tracker::new(0);
        t.handover = Some(1000);
        assert_eq!(t.to_json("web", "web", 120, 1000)["handover"], 1000);
        let prev = json!({ "state": "up", "since": 50, "handover": 1000 });
        let mut n = Tracker::new(1010);
        assert!(n.take_over(&prev, 1010));
        assert_eq!((n.reported(), n.since, n.initial), (State::Up, 50, false));
        assert!(n.to_json("web", "web", 120, 1010).get("handover").is_none());
        assert!(!Tracker::new(0).take_over(&prev, 1000 + HANDOVER_WINDOW + 1));
        assert!(!Tracker::new(0).take_over(&prev, 999));
        assert!(!Tracker::new(0).take_over(&json!({ "state": "down", "handover": 1000 }), 1000));
        assert!(!Tracker::new(0).take_over(&json!({ "state": "up", "since": 50 }), 1000));
        assert!(!Tracker::new(0).take_over(&Value::Null, 1000));
    }
}
