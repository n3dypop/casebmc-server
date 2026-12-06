//! Docker Engine's API over its unix socket, for the monitor of a compose
//! stack: the project's containers, and the events that stop one. This
//! replaces running the `docker` program at every check and keeping a
//! `docker events` process per stack.
//!
//! The socket is `/var/run/docker.sock`, or the path of a `unix://`
//! `DOCKER_HOST`. Requests are HTTP/1.0: the answer is not chunked and ends
//! when Docker closes the connection. Only containers of the project's
//! services count (`docker compose run` leftovers are left out).

use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// The events that make a compose stack down at once. Not `kill`: Docker
/// sends it for every signal, also those that do not end the container
/// (a SIGHUP that makes a server re-read its settings).
pub const STOP_EVENTS: [&str; 4] = ["die", "stop", "oom", "pause"];
const MAX_ANSWER: u64 = 4 << 20;

/// A container as `GET /containers/json` gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub name: String,
    /// `running`, `exited`, ...
    pub state: String,
    /// `Up 3 minutes (healthy)`, ...
    pub status: String,
}

fn socket() -> PathBuf {
    match std::env::var("DOCKER_HOST") {
        Ok(h) if h.starts_with("unix://") => PathBuf::from(&h["unix://".len()..]),
        _ => PathBuf::from("/var/run/docker.sock"),
    }
}

/// Percent-encodes a query value.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) })
        .collect()
}

fn project_labels(project: &str) -> Value {
    json!([format!("com.docker.compose.project={}", project), "com.docker.compose.oneoff=False"])
}

/// Sends `GET path`; returns the body to read, after a 200 answer.
fn get(path: &str, timeout: Option<Duration>) -> io::Result<BufReader<UnixStream>> {
    let mut s = UnixStream::connect(socket())?;
    s.set_read_timeout(timeout)?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    write!(s, "GET {} HTTP/1.0\r\nHost: docker\r\n\r\n", path)?;
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let code = line.split_whitespace().nth(1).unwrap_or("");
    if code != "200" {
        return Err(io::Error::other(format!("Docker answered {}", line.trim())));
    }
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 || line.trim().is_empty() {
            return Ok(r);
        }
    }
}

/// Reads `GET /containers/json`'s answer.
pub fn parse_containers(body: &str) -> Result<Vec<Container>, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("Docker's answer: {}", e))?;
    let list = v.as_array().ok_or("Docker's answer is not a list")?;
    Ok(list
        .iter()
        .map(|c| Container {
            name: c["Names"][0].as_str().unwrap_or("?").trim_start_matches('/').to_string(),
            state: c["State"].as_str().unwrap_or("").to_string(),
            status: c["Status"].as_str().unwrap_or("").to_string(),
        })
        .collect())
}

/// The containers of a Compose project, stopped ones too.
pub fn containers(project: &str, timeout: Duration) -> Result<Vec<Container>, String> {
    let filters = json!({ "label": project_labels(project) }).to_string();
    let mut body = String::new();
    get(&format!("/containers/json?all=1&filters={}", encode(&filters)), Some(timeout))
        .and_then(|r| r.take(MAX_ANSWER).read_to_string(&mut body))
        .map_err(|e| format!("Docker: {}", e))?;
    parse_containers(&body)
}

/// One event of `GET /events` as `<action> <container>`.
pub fn parse_event(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    let action = v["Action"].as_str()?;
    Some(format!("{} {}", action, v["Actor"]["Attributes"]["name"].as_str().unwrap_or("?")))
}

/// Calls `on` with each stop event of the project's containers until `on`
/// returns false or the connection ends (Docker restarting, say).
pub fn watch(project: &str, mut on: impl FnMut(String) -> bool) -> io::Result<()> {
    let filters = json!({ "type": ["container"], "label": project_labels(project), "event": STOP_EVENTS }).to_string();
    let r = get(&format!("/events?filters={}", encode(&filters)), None)?;
    for line in r.lines() {
        if let Some(ev) = parse_event(&line?) {
            if !on(ev) {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let body = r#"[{"Names":["/web-app-1"],"State":"running","Status":"Up 3 seconds (healthy)"},{"Names":[],"State":"exited"}]"#;
        let c = parse_containers(body).unwrap();
        assert_eq!(c[0], Container { name: "web-app-1".into(), state: "running".into(), status: "Up 3 seconds (healthy)".into() });
        assert_eq!((c[1].name.as_str(), c[1].status.as_str()), ("?", ""));
        assert!(parse_containers("{}").is_err());
        let ev = r#"{"Type":"container","Action":"die","Actor":{"ID":"x","Attributes":{"name":"web-app-1","exitCode":"137"}}}"#;
        assert_eq!(parse_event(ev).as_deref(), Some("die web-app-1"));
        assert_eq!(parse_event("not json"), None);
        assert_eq!(encode("{\"a\":[\"b=c\"]}"), "%7B%22a%22%3A%5B%22b%3Dc%22%5D%7D");
    }
}
