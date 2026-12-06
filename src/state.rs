//! A stack's state file, `/run/casebmc-server/<name>.json`, in casebmc's
//! services format (casebmc's `src/services.rs`):
//!
//! ```json
//! { "stack": "dns", "label": "dns", "state": "up", "since": 1767220000,
//!   "checked": 1767225600, "stale_after": 165, "ok": 3, "ng": 0,
//!   "detail": "1 container running", "values": { "queries": 1234 } }
//! ```
//!
//! The monitor writes it after every check; `handover` marks a state handed
//! to the next monitor. A state written once for good (a failed start, a
//! `stack.toml` that no longer loads) has `stale_after` 0: casebmc keeps
//! showing it until something writes the file again.

use crate::paths::Paths;
use crate::util::{atomic_write, local_datetime, make_dir, unix_secs};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum State {
    Starting,
    Up,
    Down,
    Stopping,
    Stopped,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Up => "up",
            State::Down => "down",
            State::Stopping => "stopping",
            State::Stopped => "stopped",
        }
    }
}

pub fn write(paths: &Paths, name: &str, body: &Value) {
    let path = paths.state_file(name);
    let r = make_dir(&paths.run, 0o755).and_then(|_| atomic_write(&path, body.to_string().as_bytes(), 0o644));
    if let Err(e) = r {
        println!("cannot write {}: {}", path.display(), e);
    }
}

/// Writes `down` with `detail` for good (see the module's doc).
pub fn write_down(paths: &Paths, name: &str, detail: &str) {
    let now = unix_secs();
    let detail: String = detail.chars().take(crate::util::MAX_MESSAGE_CHARS).collect();
    write(paths, name, &json!({ "stack": name, "state": "down", "since": now, "checked": now, "stale_after": 0, "detail": detail }));
}

pub fn read_json(path: &std::path::Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

pub fn read(paths: &Paths, name: &str) -> Option<Value> {
    read_json(&paths.state_file(name))
}

/// The state's word, `-` if none.
pub fn word(paths: &Paths, name: &str) -> String {
    read(paths, name).and_then(|v| v["state"].as_str().map(String::from)).unwrap_or_else(|| "-".into())
}

/// One line: the state, since when, the last check.
pub fn describe(paths: &Paths, name: &str) -> String {
    match read(paths, name) {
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

/// Marks a state left `up` by another program's monitor (casebmc-server 0.x)
/// as handed over, so that the new monitor takes it over.
pub fn hand_over_up(paths: &Paths, name: &str) -> bool {
    let Some(mut v) = read(paths, name) else { return false };
    if v["state"].as_str() != Some("up") {
        return false;
    }
    let now = unix_secs();
    v["handover"] = json!(now);
    v["checked"] = json!(now);
    write(paths, name, &v);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        assert_eq!(word(&paths, "web"), "-");
        assert!(describe(&paths, "web").contains("no record"));
        assert!(!hand_over_up(&paths, "web"));
        write_down(&paths, "web", "start failed");
        let v = read(&paths, "web").unwrap();
        assert_eq!((v["state"].as_str(), v["stale_after"].as_u64(), v["detail"].as_str()), (Some("down"), Some(0), Some("start failed")));
        assert!(describe(&paths, "web").starts_with("down (since "));
        assert!(!hand_over_up(&paths, "web"));
        write(&paths, "web", &json!({"state": "up", "since": 5}));
        assert!(hand_over_up(&paths, "web"));
        assert!(read(&paths, "web").unwrap()["handover"].as_u64().is_some());
    }
}
