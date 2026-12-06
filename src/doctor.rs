//! `doctor`: checks what the stacks rely on, and changes nothing.

use crate::paths::Paths;
use crate::stack::{self, Mode, Stack};
use crate::units;
use crate::util::{have, is_root, output_of};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

#[derive(Debug, PartialEq)]
pub enum Note {
    Ok(String),
    Warn(String),
}

/// What `/etc/docker/daemon.json` lacks of the recommended settings
/// (`packaging/docker-daemon.json.example`).
pub fn docker_daemon_gaps(text: Option<&str>) -> Vec<String> {
    let Some(text) = text else {
        return vec!["no /etc/docker/daemon.json: published ports listen on every address, logs grow without limit".into()];
    };
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return vec![format!("/etc/docker/daemon.json does not parse: {}", e)],
    };
    let mut gaps = Vec::new();
    if v["ip"].as_str() != Some("127.0.0.1") {
        gaps.push("\"ip\": \"127.0.0.1\" (ports published without an address listen on localhost only)".into());
    }
    if v["log-opts"]["max-size"].as_str().is_none() {
        gaps.push("\"log-opts\": {\"max-size\": ...} (container logs have a size limit)".into());
    }
    if v["live-restore"].as_bool() != Some(true) {
        gaps.push("\"live-restore\": true (containers keep running while dockerd restarts)".into());
    }
    gaps
}

/// Whether avahi publishes the host name on every interface (Docker's
/// bridges included, which makes the name clash and change).
pub fn avahi_unlimited(conf: &str) -> bool {
    !conf.lines().any(|l| l.trim_start().starts_with("allow-interfaces=") && l.trim().len() > "allow-interfaces=".len())
}

pub fn notes(paths: &Paths) -> Vec<Note> {
    let mut n = Vec::new();
    let names = stack::names(paths);
    let mut compose = false;
    if names.is_empty() {
        n.push(Note::Ok(format!("no stacks yet in {}", paths.stacks().display())));
    }
    for name in &names {
        match Stack::load(paths, name) {
            Ok(s) => {
                compose |= s.mode() == Mode::Compose;
                if units::up_to_date(&paths.units, &s) {
                    n.push(Note::Ok(format!("{}: stack.toml and units", name)));
                } else {
                    n.push(Note::Warn(format!("{}: its units are not the ones its stack.toml makes; install it again", name)));
                }
                if let (Mode::Unit, Some(user)) = (s.mode(), &s.spec.user) {
                    if !Path::new("/var/lib/systemd/linger").join(user).exists() {
                        n.push(Note::Warn(format!(
                            "{}: {}'s units stop when {} logs out (loginctl enable-linger {})",
                            name, user, user, user
                        )));
                    }
                }
                if stack::secrets(&s.dir).iter().any(|m| m.required) {
                    if !is_root() {
                        n.push(Note::Ok(format!("{}: its secrets are checked only as root (sudo casebmc-server doctor)", name)));
                    } else {
                        for m in s.missing_secrets(paths).into_iter().filter(|m| m.required) {
                            n.push(Note::Warn(format!(
                                "{}: secret `{}` is missing ({})",
                                name,
                                m.name,
                                paths.secrets(name).join(&m.name).display()
                            )));
                        }
                    }
                }
            }
            Err(e) => n.push(Note::Warn(e)),
        }
    }
    if compose || have("docker") {
        let mut c = Command::new("docker");
        c.args(["compose", "version", "--short"]);
        let v = output_of(c);
        if v.is_empty() {
            n.push(Note::Warn("docker compose is missing (docker-compose-plugin)".into()));
        } else {
            n.push(Note::Ok(format!("docker compose {}", v)));
        }
        let gaps = docker_daemon_gaps(std::fs::read_to_string("/etc/docker/daemon.json").ok().as_deref());
        if gaps.is_empty() {
            n.push(Note::Ok("/etc/docker/daemon.json".into()));
        }
        for g in gaps {
            n.push(Note::Warn(format!("docker: {} (see /usr/share/casebmc-server/docker-daemon.json.example)", g)));
        }
        match std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers") {
            Ok(c) if c.split_whitespace().any(|w| w == "memory") => n.push(Note::Ok("memory cgroup (mem_limit works)".into())),
            _ => n.push(Note::Warn(
                "no memory cgroup: mem_limit does nothing (Raspberry Pi: add cgroup_enable=memory to /boot/firmware/cmdline.txt, reboot)"
                    .into(),
            )),
        }
        if let Ok(conf) = std::fs::read_to_string("/etc/avahi/avahi-daemon.conf") {
            if avahi_unlimited(&conf) {
                n.push(Note::Warn(
                    "avahi publishes the host name on Docker's bridges too, and may rename it (host-2.local): set allow-interfaces= in /etc/avahi/avahi-daemon.conf".into(),
                ));
            } else {
                n.push(Note::Ok("avahi: allow-interfaces".into()));
            }
        }
    }
    n
}

/// Prints the notes; returns how many warnings.
pub fn doctor(paths: &Paths) -> usize {
    let mut warnings = 0;
    for note in notes(paths) {
        match note {
            Note::Ok(m) => println!("ok    {}", m),
            Note::Warn(m) => {
                warnings += 1;
                println!("warn  {}", m);
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_settings() {
        let good = include_str!("../packaging/docker-daemon.json.example");
        assert!(docker_daemon_gaps(Some(good)).is_empty());
        assert_eq!(docker_daemon_gaps(Some("{}")).len(), 3);
        assert_eq!(docker_daemon_gaps(None).len(), 1);
        assert!(docker_daemon_gaps(Some("{")).first().unwrap().contains("parse"));
    }

    #[test]
    fn avahi_interfaces() {
        assert!(avahi_unlimited("[server]\n#allow-interfaces=eth0\n"));
        assert!(avahi_unlimited("[server]\nallow-interfaces=\n"));
        assert!(!avahi_unlimited("[server]\nallow-interfaces=wlan0\n"));
    }
}
