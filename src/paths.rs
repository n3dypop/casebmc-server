//! Where things are.

use std::path::PathBuf;

/// The program, as the units run it.
pub const PROGRAM: &str = "/usr/sbin/casebmc-server";

#[derive(Debug, Clone)]
pub struct Paths {
    /// `/etc/casebmc-server`: `stacks/<name>/` and `secrets/<name>/`.
    pub etc: PathBuf,
    /// `/run/casebmc-server`: the monitors' states (`<name>.json`, read by
    /// casebmc) and `env/<name>.env`.
    pub run: PathBuf,
    /// `/var/lib/casebmc-server/<name>/`: what a stack keeps across reboots.
    pub lib: PathBuf,
    /// `/etc/systemd/system`: the units written for the stacks.
    pub units: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            etc: "/etc/casebmc-server".into(),
            run: "/run/casebmc-server".into(),
            lib: "/var/lib/casebmc-server".into(),
            units: "/etc/systemd/system".into(),
        }
    }
}

impl Paths {
    /// Everything under `root`.
    #[cfg(test)]
    pub fn under(root: &std::path::Path) -> Paths {
        Paths { etc: root.join("etc"), run: root.join("run"), lib: root.join("lib"), units: root.join("units") }
    }

    pub fn stacks(&self) -> PathBuf {
        self.etc.join("stacks")
    }

    pub fn stack(&self, name: &str) -> PathBuf {
        self.stacks().join(name)
    }

    /// The stack's secrets (root only), given to its commands as `SECRETS_DIR`.
    pub fn secrets(&self, name: &str) -> PathBuf {
        self.etc.join("secrets").join(name)
    }

    /// Where `install` unpacks a stack before checking it.
    pub fn work(&self) -> PathBuf {
        self.etc.join(".work")
    }

    pub fn state_file(&self, name: &str) -> PathBuf {
        self.run.join(format!("{}.json", name))
    }

    pub fn env_dir(&self) -> PathBuf {
        self.run.join("env")
    }

    /// `ENV_FILE`: written by `before_start`, read by Docker Compose.
    pub fn env_file(&self, name: &str) -> PathBuf {
        self.env_dir().join(format!("{}.env", name))
    }

    pub fn lib_dir(&self, name: &str) -> PathBuf {
        self.lib.join(name)
    }

    /// `STATE_DIR`: the stack's own data across reboots (owned by its `user`).
    pub fn data(&self, name: &str) -> PathBuf {
        self.lib_dir(name).join("data")
    }

    /// The result of the last timed run.
    pub fn last_run(&self, name: &str) -> PathBuf {
        self.lib_dir(name).join("last-run.json")
    }
}
