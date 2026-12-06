//! The monitor of one stack (`casebmc-server-monitor@<name>.service`):
//! checks the stack, runs `on_up` / `on_down` when its state changes and
//! writes the state where casebmc reads it (`/run/casebmc-server/<name>.json`,
//! casebmc's services format).
//!
//! States: `starting` (just started, no verdict yet), `up`, `down`,
//! `stopping` (the monitor is ending) and `stopped` (ended with the stack).
//!
//! - At start the stack counts as down: `on_down` runs once (until it
//!   succeeds), so the safe side holds until checks say otherwise.
//! - `up_after` passing checks in a row make it up and run `on_up`.
//! - `down_after` failing checks in a row make it down and run `on_down`
//!   (retried at the next check when it fails).
//! - Compose: a container of the stack exiting (`die`), stopped, running out
//!   of memory or paused makes it down at once. A signal alone (`kill`, such
//!   as a SIGHUP that makes a server re-read its settings) does not.
//! - When the monitor ends (the stack stopping, shutdown, or the monitor
//!   failing), `on_down` runs. The state left is `stopped` when the stack
//!   was stopped, `down` when the monitor or the stack failed.
//! - The one exception is a restart of the monitor alone (`systemctl
//!   restart`, or a package upgrade) while the stack keeps running and the
//!   state is `up`: the old monitor hands over without `on_down`, and the
//!   new one, started within `HANDOVER_WINDOW`, begins `up`.
//!
//! The check is `check` when set, else by kind: compose, every container
//! running (and healthy, if it has a health check); local and unit, the
//! unit active; schedule, the last run succeeded.
//!
//! After each check the monitor runs `info`, when set, and puts what it
//! prints (`key=value` lines, see [`parse_values`]) in the state as
//! `values`, for casebmc's OLED pages. A failing `info` leaves no values.

use crate::paths::Paths;
use crate::stack::{Mode, Stack};
use crate::units::{self, Target};
use crate::util::{atomic_write, local_datetime, local_minute, make_dir, run_captured, unix_secs};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Docker events that make a stack down at once.
/// Not `kill`: Docker sends it for every signal, also those that do not end
/// the container; one that does is followed by `die`.
const STOP_ACTIONS: [&str; 4] = ["die", "stop", "oom", "pause"];
const HOOK_TIMEOUT: Duration = Duration::from_secs(90);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOCKER_TIMEOUT: Duration = Duration::from_secs(15);
const INFO_TIMEOUT: Duration = Duration::from_secs(15);
/// At most this many values from `info` (the first are kept).
pub const MAX_VALUES: usize = 16;
/// Longer text values are cut.
pub const MAX_VALUE_CHARS: usize = 64;
/// How long after a handover a new monitor may take it over.
pub const HANDOVER_WINDOW: u64 = 120;

#[derive(Debug, Clone, PartialEq)]
pub struct Conf {
    pub check: String,
    pub on_up: String,
    pub on_down: String,
    pub info: String,
    pub interval: u64,
    pub up_after: u32,
    pub down_after: u32,
    pub restart_after: u32,
}

impl Default for Conf {
    fn default() -> Self {
        Conf {
            check: String::new(),
            on_up: String::new(),
            on_down: String::new(),
            info: String::new(),
            interval: 10,
            up_after: 3,
            down_after: 2,
            restart_after: 0,
        }
    }
}

impl Conf {
    pub fn of(s: &Stack) -> Conf {
        let t = &s.spec;
        let text = |v: &Option<String>| v.clone().unwrap_or_default();
        Conf {
            check: text(&t.check),
            on_up: text(&t.on_up),
            on_down: text(&t.on_down),
            info: text(&t.info),
            interval: t.interval,
            up_after: t.up_after,
            down_after: t.down_after,
            restart_after: t.restart_after,
        }
    }

    /// How long casebmc keeps the state fresh: two checks and the slowest
    /// `on_down`, at least casebmc-server's 120 s.
    pub fn stale_after(&self) -> u64 {
        (2 * self.interval + HOOK_TIMEOUT.as_secs() + 30).max(120)
    }
}

/// The result of one check.
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    Pass(String),
    Fail(String),
    /// Neither: a health check is still starting.
    Wait(String),
}

fn field<'a>(r: &[&'a str], i: usize) -> &'a str {
    r.get(i).copied().unwrap_or("")
}

/// The default check of a compose stack, from
/// `docker ps --format '{{.Names}}\t{{.State}}\t{{.Status}}'`.
pub fn judge_containers(ps: &str) -> Check {
    let rows: Vec<Vec<&str>> = ps.lines().filter(|l| !l.trim().is_empty()).map(|l| l.split('\t').collect()).collect();
    if rows.is_empty() {
        return Check::Fail("no containers".into());
    }
    let bad: Vec<String> = rows
        .iter()
        .filter(|r| field(r, 1) != "running" || field(r, 2).contains("(unhealthy)"))
        .map(|r| format!("{}={}", field(r, 0), field(r, 1)))
        .collect();
    if !bad.is_empty() {
        return Check::Fail(bad.join(", "));
    }
    let starting: Vec<&str> = rows.iter().filter(|r| field(r, 2).contains("(health: starting)")).map(|r| field(r, 0)).collect();
    if !starting.is_empty() {
        return Check::Wait(format!("waiting for health checks: {}", starting.join(", ")));
    }
    Check::Pass(if rows.len() == 1 { "1 container running".into() } else { format!("{} containers running", rows.len()) })
}

/// The default check of a local or unit stack, from the unit's `ActiveState`.
pub fn judge_unit(unit: &str, active_state: &str) -> Check {
    match active_state {
        "active" | "reloading" => Check::Pass(format!("{} active", unit)),
        "activating" => Check::Wait(format!("{} starting", unit)),
        "" => Check::Fail(format!("{}: no state", unit)),
        s => Check::Fail(format!("{} {}", unit, s)),
    }
}

/// Whether `k` can name a value: 1-32 of `a-z`, `0-9`, `_`.
pub fn is_value_key(k: &str) -> bool {
    (1..=32).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Reads what `info` printed: one `key=value` per line. A value written as
/// a decimal number (`12`, `-3.5`) is a number, anything else text (control
/// characters become spaces, at most `MAX_VALUE_CHARS`). Empty lines and
/// lines starting with `#` are passed over; a key seen again keeps its first
/// value. Returns the values and the lines that were not `key=value`.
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
        let numeric = !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'));
        let value = match v.parse::<f64>() {
            Ok(n) if numeric && n.is_finite() => v.parse::<i64>().map_or_else(|_| json!(n), |i| json!(i)),
            _ => json!(v.chars().map(|c| if c.is_control() { ' ' } else { c }).take(MAX_VALUE_CHARS).collect::<String>()),
        };
        values.insert(k.to_string(), value);
    }
    (values, skipped)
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Word {
    Starting,
    Up,
    Down,
    Stopping,
    Stopped,
}

impl Word {
    pub fn name(self) -> &'static str {
        match self {
            Word::Starting => "starting",
            Word::Up => "up",
            Word::Down => "down",
            Word::Stopping => "stopping",
            Word::Stopped => "stopped",
        }
    }
}

/// What the monitor knows, without the commands it runs (tested alone).
#[derive(Debug, Clone)]
pub struct Tracker {
    pub state: Word,
    pub since: u64,
    pub ok: u32,
    pub ng: u32,
    pub last: String,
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
        Tracker { state: Word::Starting, since: now, ok: 0, ng: 0, last: String::new(), initial: true, handover: None, values: Map::new() }
    }

    /// Begins from the state a previous monitor handed over, if it did so
    /// `up` within `HANDOVER_WINDOW` of `now`.
    pub fn take_over(&mut self, prev: &Value, now: u64) -> bool {
        let at = prev["handover"].as_u64();
        let fresh = at.is_some_and(|t| t <= now && now - t <= HANDOVER_WINDOW);
        if !fresh || prev["state"].as_str() != Some("up") {
            return false;
        }
        self.state = Word::Up;
        self.initial = false;
        self.since = prev["since"].as_u64().unwrap_or(now);
        self.last = "taken over from the previous monitor".into();
        true
    }

    pub fn reported(&self) -> Word {
        if self.initial && self.state == Word::Down {
            Word::Starting
        } else {
            self.state
        }
    }

    /// Takes a check's result; returns the state to move to and whether to
    /// restart the stack.
    pub fn checked(&mut self, c: Check, conf: &Conf) -> (Option<Word>, bool) {
        match c {
            Check::Pass(m) => {
                self.ok += 1;
                self.ng = 0;
                self.last = m;
            }
            Check::Fail(m) => {
                self.ok = 0;
                self.ng += 1;
                self.last = m;
            }
            Check::Wait(m) => self.last = m,
        }
        if self.ng >= conf.down_after {
            self.initial = false;
        }
        let to = if self.ok >= conf.up_after && self.state != Word::Up {
            Some(Word::Up)
        } else if self.ng >= conf.down_after && self.state != Word::Down {
            Some(Word::Down)
        } else {
            None
        };
        let restart = conf.restart_after > 0 && self.ng > 0 && self.ng.is_multiple_of(conf.restart_after);
        (to, restart)
    }

    /// Takes a Docker event (`<action> <container>`); returns `Down` when it
    /// stops a container.
    pub fn event(&mut self, ev: &str) -> Option<Word> {
        if !STOP_ACTIONS.contains(&ev.split_whitespace().next().unwrap_or("")) {
            return None;
        }
        self.ok = 0;
        self.initial = false;
        self.last = format!("event: {}", ev);
        (self.state != Word::Down).then_some(Word::Down)
    }

    /// After the command of a move ran: the move holds only if it succeeded.
    pub fn moved(&mut self, to: Word, hook_ok: bool, now: u64) {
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
            "detail": self.last,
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
    conf: Conf,
    target: Target,
    t: Tracker,
    /// The last problem with `info` written to the log (written once).
    info_note: String,
}

impl Monitor<'_> {
    fn new<'a>(paths: &'a Paths, stack: &'a Stack, t: Tracker) -> Monitor<'a> {
        Monitor { paths, stack, conf: Conf::of(stack), target: units::main_target(stack), t, info_note: String::new() }
    }

    /// Runs `info` and keeps its values (none when it fails).
    fn info(&mut self) {
        if self.conf.info.is_empty() {
            return;
        }
        let o = self.sh(&self.conf.info, INFO_TIMEOUT);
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

    fn save(&self) {
        let body = self.t.to_json(&self.stack.name, self.stack.label(), self.conf.stale_after(), unix_secs());
        write_state(self.paths, &self.stack.name, &body);
    }

    fn sh(&self, script: &str, timeout: Duration) -> crate::util::Outcome {
        run_captured(self.stack.sh(self.paths, script), timeout)
    }

    /// Runs `on_up` or `on_down`; nothing set counts as success.
    fn hook(&self, up: bool) -> bool {
        let (key, script) = if up { ("on_up", &self.conf.on_up) } else { ("on_down", &self.conf.on_down) };
        if script.is_empty() {
            return true;
        }
        let o = self.sh(script, HOOK_TIMEOUT);
        println!("{}: {} ({})", key, if o.ok { "done" } else { "failed" }, o.message);
        o.ok
    }

    fn go(&mut self, to: Word, reason: &str) {
        if to == self.t.state {
            return;
        }
        println!("{} -> {}: {}", self.t.state.name(), to.name(), reason);
        let ok = self.hook(to == Word::Up);
        self.t.moved(to, ok, unix_secs());
        self.save();
    }

    fn check(&self) -> Check {
        if !self.conf.check.is_empty() {
            let o = self.sh(&self.conf.check, CHECK_TIMEOUT);
            return if o.ok { Check::Pass(o.message) } else { Check::Fail(o.message) };
        }
        match self.stack.mode() {
            Mode::Compose => {
                let mut c = Command::new("docker");
                c.args(["ps", "-a", "--filter", &format!("label=com.docker.compose.project={}", self.stack.name)])
                    .args(["--format", "{{.Names}}\t{{.State}}\t{{.Status}}"]);
                let o = run_captured(c, DOCKER_TIMEOUT);
                if !o.ok {
                    return Check::Fail(format!("docker ps: {}", o.message));
                }
                judge_containers(&o.stdout)
            }
            Mode::Exec | Mode::Unit => judge_unit(self.target.unit(), &self.target.show("ActiveState")),
            Mode::Schedule => judge_last_run(read_json(&self.paths.last_run(&self.stack.name)).as_ref()),
        }
    }
}

pub fn write_state(paths: &Paths, name: &str, body: &Value) {
    let path = paths.state_file(name);
    let r = make_dir(&paths.run, 0o755).and_then(|_| atomic_write(&path, body.to_string().as_bytes(), 0o644));
    if let Err(e) = r {
        println!("cannot write {}: {}", path.display(), e);
    }
}

pub fn read_json(path: &std::path::Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

pub fn read_state(paths: &Paths, name: &str) -> Option<Value> {
    read_json(&paths.state_file(name))
}

/// Feeds the stack's container events into `tx`, reconnecting to Docker
/// when the stream ends.
fn watch_events(project: String, tx: mpsc::Sender<String>) {
    loop {
        let child = Command::new("docker")
            .args(["events", "--filter", "type=container"])
            .args(["--filter", &format!("label=com.docker.compose.project={}", project)])
            .args(["--format", "{{.Action}} {{.Actor.Attributes.name}}"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn();
        match child {
            Ok(mut ch) => {
                if let Some(out) = ch.stdout.take() {
                    for line in BufReader::new(out).lines().map_while(Result::ok) {
                        if tx.send(line.trim().to_string()).is_err() {
                            let _ = ch.kill();
                            let _ = ch.wait();
                            return;
                        }
                    }
                }
                let _ = ch.wait();
            }
            Err(e) => println!("cannot read Docker events: {}", e),
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// `ExecStart` of the monitor's unit. Runs until stopped.
pub fn run(paths: &Paths, name: &str) -> Result<(), String> {
    let stack = Stack::load(paths, name)?;
    let mut m = Monitor::new(paths, &stack, Tracker::new(unix_secs()));
    let interval = Duration::from_secs(m.conf.interval);
    println!(
        "monitoring {} ({}): {}, every {} s",
        name,
        stack.mode().word(),
        if m.conf.check.is_empty() { "the default check" } else { &m.conf.check },
        m.conf.interval
    );
    let prev = read_state(paths, name).unwrap_or(Value::Null);
    if m.t.take_over(&prev, unix_secs()) {
        println!("taken over from the previous monitor: up, no on_down");
        m.save();
    } else {
        m.save();
        // Down to begin with: the safe side.
        while !m.hook(false) {
            m.save();
            std::thread::sleep(interval);
        }
        m.t.state = Word::Down;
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
                    let reason = m.t.last.clone();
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
        let (to, restart) = m.t.checked(c, &m.conf);
        if let Some(to) = to {
            let reason = m.t.last.clone();
            m.go(to, &reason);
        }
        if restart {
            println!("{} failed checks in a row: restarting {}", m.t.ng, m.target.describe());
            let _ = m.target.systemctl(&["restart", "--no-block"]).stdin(Stdio::null()).status();
        }
        m.save();
    }
}

/// Why the monitor ended, and the state to leave: `stopped` when the stack
/// was stopped (or the host shuts down), `down` when the monitor itself or
/// the stack failed. systemd passes `SERVICE_RESULT` to `ExecStopPost`.
fn end_reason(target: &Target) -> (Word, String) {
    let result = std::env::var("SERVICE_RESULT").unwrap_or_else(|_| "success".into());
    if result != "success" {
        return (Word::Down, format!("the monitor failed ({})", result));
    }
    let mut c = target.systemctl(&["show", "-P", "Result"]);
    c.stdin(Stdio::null());
    let o = run_captured(c, Duration::from_secs(10));
    if !o.ok {
        return (Word::Down, format!("cannot read the stack's state ({})", o.message));
    }
    match o.stdout.trim() {
        "success" | "" => (Word::Stopped, "stopped".into()),
        r => (Word::Down, format!("{} failed ({})", target.unit(), r)),
    }
}

/// Whether the monitor ends only to start again while its stack keeps
/// running: `jobs` is `systemctl list-jobs --no-legend` (JOB UNIT TYPE
/// STATE), `main_state` the main unit's `ActiveState`.
pub fn restarting_alone(jobs: &str, monitor_unit: &str, main_unit: &str, main_state: &str) -> bool {
    let mut restart = false;
    for l in jobs.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        match (f.get(1), f.get(2)) {
            (Some(u), _) if *u == main_unit => return false,
            (Some(u), Some(t)) if *u == monitor_unit => restart = matches!(*t, "restart" | "try-restart" | "reload-or-restart"),
            _ => {}
        }
    }
    restart && main_state == "active"
}

/// Asks systemd whether this stop is a restart of the monitor alone (see
/// `restarting_alone`); any doubt counts as no.
fn handing_over(name: &str, target: &Target) -> bool {
    if std::env::var("SERVICE_RESULT").map_or(true, |r| r != "success") {
        return false;
    }
    let jobs = run_captured(units::systemctl(&["list-jobs", "--no-legend", "--no-pager"]), Duration::from_secs(10));
    let state = run_captured(target.systemctl(&["show", "-P", "ActiveState"]), Duration::from_secs(10));
    jobs.ok && state.ok && restarting_alone(&jobs.stdout, &units::monitor_unit(name), target.unit(), state.stdout.trim())
}

/// `ExecStopPost` of the monitor's unit: runs `on_down` (6 tries, 5 s
/// apart), except when handing over `up` to the next monitor.
pub fn stop(paths: &Paths, name: &str) -> Result<(), String> {
    let stack = Stack::load(paths, name)?;
    let target = units::main_target(&stack);
    let prev = read_state(paths, name);
    let now = unix_secs();
    if prev.as_ref().and_then(|v| v["state"].as_str()) == Some("up") && handing_over(name, &target) {
        let mut t = Tracker::new(now);
        t.state = Word::Up;
        t.initial = false;
        t.since = prev.as_ref().and_then(|v| v["since"].as_u64()).unwrap_or(now);
        t.last = "the monitor is restarting; the stack keeps running".into();
        t.handover = Some(now);
        Monitor::new(paths, &stack, t).save();
        println!("handing over to the next monitor: up, no on_down");
        return Ok(());
    }
    let mut m = Monitor::new(paths, &stack, Tracker::new(now));
    m.t.initial = false;
    m.t.state = Word::Stopping;
    m.t.last = "the monitor is stopping".into();
    m.save();
    let (end, why) = end_reason(&target);
    for i in 0..6 {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(5));
        }
        if m.hook(false) {
            m.t.state = end;
            m.t.last = why;
            m.save();
            return Ok(());
        }
    }
    m.t.state = Word::Down;
    m.t.last = format!("{} (on_down failed)", why);
    m.save();
    Err(format!("on_down of {} failed", name))
}

/// Marks a state left `up` by another program's monitor (casebmc-server 0.x)
/// as handed over, so that the new monitor takes it over.
pub fn hand_over_up(paths: &Paths, name: &str) -> bool {
    let Some(mut v) = read_state(paths, name) else { return false };
    if v["state"].as_str() != Some("up") {
        return false;
    }
    let now = unix_secs();
    v["handover"] = json!(now);
    v["checked"] = json!(now);
    write_state(paths, name, &v);
    true
}

/// The monitor's state word, `-` if none.
pub fn state_word(paths: &Paths, name: &str) -> String {
    read_state(paths, name).and_then(|v| v["state"].as_str().map(String::from)).unwrap_or_else(|| "-".into())
}

/// One line: the state, since when, the last check.
pub fn describe(paths: &Paths, name: &str) -> String {
    match read_state(paths, name) {
        Some(v) => {
            let t = |k: &str| v[k].as_u64().map(local_datetime).unwrap_or_else(|| "?".into());
            format!(
                "{} (since {}; last check {}: {})",
                v["state"].as_str().unwrap_or("?"),
                t("since"),
                t("checked"),
                v["detail"].as_str().unwrap_or("")
            )
        }
        None => "no record (the monitor is not running)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_checks() {
        assert_eq!(judge_containers(""), Check::Fail("no containers".into()));
        assert_eq!(
            judge_containers("a\trunning\tUp 2 hours\nb\trunning\tUp 1 hour (healthy)\n"),
            Check::Pass("2 containers running".into())
        );
        assert_eq!(judge_containers("a\texited\tExited (1)\nb\trunning\tUp (unhealthy)\n"), Check::Fail("a=exited, b=running".into()));
        assert!(matches!(judge_containers("a\trunning\tUp 3 seconds (health: starting)\n"), Check::Wait(_)));
        assert_eq!(judge_unit("x.service", "active"), Check::Pass("x.service active".into()));
        assert!(matches!(judge_unit("x.service", "activating"), Check::Wait(_)));
        assert_eq!(judge_unit("x.service", "failed"), Check::Fail("x.service failed".into()));
        assert_eq!(judge_last_run(None), Check::Pass("not run yet".into()));
        assert!(matches!(judge_last_run(Some(&json!({"time": 1, "ok": true}))), Check::Pass(m) if m.starts_with("ran ")));
        assert!(
            matches!(judge_last_run(Some(&json!({"time": 1, "ok": false, "result": "exit-code"}))), Check::Fail(m) if m.ends_with(": exit-code"))
        );
    }

    #[test]
    fn up_and_down_take_runs_of_checks() {
        let conf = Conf::default();
        let mut t = Tracker::new(0);
        t.state = Word::Down;
        assert_eq!(t.reported(), Word::Starting);
        let pass = || Check::Pass("ok".into());
        let fail = || Check::Fail("bad".into());
        assert_eq!(t.checked(pass(), &conf), (None, false));
        // A health check still starting does not break the run.
        assert_eq!(t.checked(Check::Wait("w".into()), &conf), (None, false));
        assert_eq!(t.checked(pass(), &conf), (None, false));
        assert_eq!(t.checked(pass(), &conf), (Some(Word::Up), false));
        t.moved(Word::Up, true, 5);
        assert_eq!((t.reported(), t.since), (Word::Up, 5));
        assert_eq!(t.checked(fail(), &conf), (None, false));
        assert_eq!(t.checked(fail(), &conf), (Some(Word::Down), false));
        // on_down failed: still up, and tried again at the next check.
        t.moved(Word::Down, false, 9);
        assert_eq!(t.state, Word::Up);
        assert_eq!(t.checked(fail(), &conf), (Some(Word::Down), false));
    }

    #[test]
    fn events_and_restarts() {
        let conf = Conf { restart_after: 2, ..Conf::default() };
        let mut t = Tracker::new(0);
        t.state = Word::Up;
        assert_eq!(t.event("start web-1"), None);
        // A signal alone (a reload by SIGHUP) or an exec ending is no stop.
        assert_eq!(t.event("kill web-1"), None);
        assert_eq!(t.event("exec_die web-1"), None);
        assert_eq!(t.event("die web-1"), Some(Word::Down));
        assert_eq!(t.last, "event: die web-1");
        t.moved(Word::Down, true, 1);
        assert_eq!(t.event("kill web-1"), None);
        let fail = || Check::Fail("bad".into());
        assert_eq!(t.checked(fail(), &conf), (None, false));
        assert_eq!(t.checked(fail(), &conf), (None, true));
        assert_eq!(t.checked(fail(), &conf), (None, false));
        assert_eq!(t.checked(fail(), &conf), (None, true));
    }

    #[test]
    fn states_and_hooks() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        std::fs::create_dir_all(paths.stack("web")).unwrap();
        std::fs::write(
            paths.stack("web").join("stack.toml"),
            "kind = \"local\"\nexec = \"x\"\nlabel = \"W\"\ninterval = 300\non_down = \"test \\\"$STACK\\\" = web\"\non_up = \"exit 1\"\n",
        )
        .unwrap();
        let s = Stack::load(&paths, "web").unwrap();
        let m = Monitor::new(&paths, &s, Tracker::new(100));
        m.save();
        assert_eq!(state_word(&paths, "web"), "starting");
        assert_eq!(state_word(&paths, "db"), "-");
        let v = read_state(&paths, "web").unwrap();
        assert_eq!((v["label"].as_str(), v["stale_after"].as_u64()), (Some("W"), Some(720)));
        assert!(describe(&paths, "web").starts_with("starting (since "));
        assert!(describe(&paths, "db").contains("no record"));
        assert!(m.hook(false));
        assert!(!m.hook(true));
        assert_eq!(Conf::default().stale_after(), 140);
        // Another monitor's up state, handed over.
        assert!(!hand_over_up(&paths, "web"));
        write_state(&paths, "web", &json!({"state": "up", "since": 5}));
        assert!(hand_over_up(&paths, "web"));
        assert!(Tracker::new(0).take_over(&read_state(&paths, "web").unwrap(), unix_secs()));
    }

    #[test]
    fn info_values() {
        let (v, skipped) = parse_values(
            "queries=1234\nratio = 12.5\n# a comment\n\nneg=-3\nversion=1.2.3\nip=100.64.0.1\nname=AdGuard\tHome\nempty=\n\
             queries=9\nBad=1\nno value here\nbig=1e400\nplus=+5\n",
        );
        assert_eq!(v["queries"], json!(1234));
        assert_eq!(v["ratio"], json!(12.5));
        assert_eq!(v["neg"], json!(-3));
        assert_eq!(v["version"], json!("1.2.3"));
        assert_eq!(v["ip"], json!("100.64.0.1"));
        assert_eq!(v["name"], json!("AdGuard Home"));
        assert_eq!(v["empty"], json!(""));
        assert_eq!(v["big"], json!("1e400"));
        assert_eq!(v["plus"], json!(5));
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
        let s = Stack::load(&paths, "web").unwrap();
        let mut m = Monitor::new(&paths, &s, Tracker::new(100));
        m.info();
        m.save();
        assert_eq!(read_state(&paths, "web").unwrap()["values"], json!({"stack": "web", "n": 3}));
        m.conf.info = "echo n=4; exit 1".into();
        m.info();
        m.save();
        assert!(read_state(&paths, "web").unwrap().get("values").is_none(), "a failing info leaves no values");
        assert!(m.info_note.starts_with("info failed"));
    }

    #[test]
    fn handover_only_on_a_restart_of_the_monitor_alone() {
        let (mon, stack) = ("casebmc-server-monitor@web.service", "casebmc-server-stack@web.service");
        let restart = "123 casebmc-server-monitor@web.service restart running\n";
        assert!(restarting_alone(restart, mon, stack, "active"));
        assert!(restarting_alone("9 casebmc-server-monitor@web.service try-restart running\n", mon, stack, "active"));
        // Stopped (the stack stopping, shutdown), or no job seen: on_down.
        assert!(!restarting_alone("123 casebmc-server-monitor@web.service stop running\n", mon, stack, "active"));
        assert!(!restarting_alone("", mon, stack, "active"));
        // The stack has a job of its own (restart, stop) or is not active.
        assert!(!restarting_alone(&format!("{}124 casebmc-server-stack@web.service restart waiting\n", restart), mon, stack, "active"));
        assert!(!restarting_alone(restart, mon, stack, "deactivating"));
        // Another stack's jobs do not count.
        assert!(restarting_alone(&format!("{}5 casebmc-server-stack@db.service stop running\n", restart), mon, stack, "active"));
        assert!(!restarting_alone("123 casebmc-server-monitor@webx.service restart running\n", mon, stack, "active"));
    }

    #[test]
    fn take_over_needs_a_fresh_up_handover() {
        let mut t = Tracker::new(0);
        t.handover = Some(1000);
        assert_eq!(t.to_json("web", "web", 120, 1000)["handover"], 1000);
        let prev = json!({ "state": "up", "since": 50, "handover": 1000 });
        let mut n = Tracker::new(1010);
        assert!(n.take_over(&prev, 1010));
        assert_eq!((n.reported(), n.since, n.initial), (Word::Up, 50, false));
        assert!(n.to_json("web", "web", 120, 1010).get("handover").is_none());
        assert!(!Tracker::new(0).take_over(&prev, 1000 + HANDOVER_WINDOW + 1));
        assert!(!Tracker::new(0).take_over(&prev, 999));
        assert!(!Tracker::new(0).take_over(&json!({ "state": "down", "handover": 1000 }), 1000));
        assert!(!Tracker::new(0).take_over(&json!({ "state": "up", "since": 50 }), 1000));
        assert!(!Tracker::new(0).take_over(&Value::Null, 1000));
    }
}
