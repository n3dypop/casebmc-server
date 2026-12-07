//! The `casebmc-server` command.

use crate::install::{self, Source};
use crate::paths::Paths;
use crate::util::is_root;
use crate::{commands, doctor, monitor, secret, state, steps, systemd, web};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "casebmc-server",
    version,
    about = "Stacks of a home server, started by systemd and watched by monitors whose states casebmc shows.",
    after_help = "A stack is /etc/casebmc-server/stacks/<name>/ with a stack.toml; stack-push sends one from another machine.\n\
                  Commands that change something need root (sudo is used otherwise)."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Every stack: its mode, whether it runs, the monitor's state.
    List,
    /// A stack: its units, its monitor (and its containers).
    Status { name: String },
    /// Start a stack, now and at every boot.
    Start { name: String },
    /// Stop a stack, and no longer start it at boot (its monitor runs on_down first).
    Stop {
        name: String,
        /// Needed for a stack marked critical.
        #[arg(long)]
        force: bool,
    },
    /// Stop and start a stack (after changing its files, say).
    Restart { name: String },
    /// Re-read a running stack's settings without stopping it (its reload).
    Reload { name: String },
    /// Logs: the containers', or the journal of the stack's unit. Further
    /// arguments go to docker compose logs or journalctl (-f, -n 50, ...).
    Logs {
        name: String,
        /// The monitor's journal instead.
        #[arg(long)]
        monitor: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a stack with a schedule now, and wait for it.
    Run { name: String },
    /// Run a stack's setup again.
    Setup { name: String },
    /// Install or update a stack from a tar on standard input (what stack-push sends).
    Install {
        name: String,
        /// From this tar file instead.
        #[arg(long, conflicts_with = "dir")]
        file: Option<PathBuf>,
        /// From this directory on this machine (e.g. /usr/share/casebmc-server/stacks/os-update).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Stop a stack and remove it (secrets and STATE_DIR stay, unless --purge).
    Remove {
        name: String,
        /// Needed for a stack marked critical.
        #[arg(long)]
        force: bool,
        /// Remove its secrets and STATE_DIR too.
        #[arg(long)]
        purge: bool,
    },
    /// A stack's secrets: which are set, or set one (asked for without being
    /// shown, or read from standard input). Values are never printed.
    Secret {
        name: String,
        /// The secret to set (a name in the stack's secrets.example).
        secret: Option<String>,
        /// Remove it instead.
        #[arg(long, requires = "secret")]
        remove: bool,
    },
    /// Check a stack directory (a template too), or every installed stack.
    Check { dir: Option<PathBuf> },
    /// Check what the stacks rely on (Docker's settings, memory cgroup, ...); changes nothing.
    Doctor,
    /// The dashboard: the stacks and casebmc in a browser (casebmc-server-web.service runs it).
    Web {
        /// Address and port to listen on.
        #[arg(long, default_value = web::DEFAULT_LISTEN)]
        listen: String,
    },
    /// Make a new token for the dashboard's changes and logs, and print it
    /// (the old one stops working).
    WebToken,
    #[command(name = "_web-helper", hide = true)]
    WebHelper,
    #[command(name = "_before-start", hide = true)]
    BeforeStart { name: String },
    #[command(name = "_compose-up", hide = true)]
    ComposeUp { name: String },
    #[command(name = "_compose-down", hide = true)]
    ComposeDown { name: String },
    #[command(name = "_stopped", hide = true)]
    Stopped { name: String },
    #[command(name = "_exec", hide = true)]
    Exec { name: String },
    #[command(name = "_ran", hide = true)]
    Ran { name: String },
    #[command(name = "_reload", hide = true)]
    ReloadStep { name: String },
    #[command(name = "_monitor", hide = true)]
    Monitor { name: String },
    #[command(name = "_monitor-stop", hide = true)]
    MonitorStop { name: String },
    #[command(name = "_state", hide = true)]
    State { name: String },
    #[command(name = "_regen", hide = true)]
    Regen,
    #[command(name = "_prerm", hide = true)]
    Prerm,
}

/// Runs this command again through sudo.
fn as_root() -> String {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().unwrap_or_else(|_| crate::paths::PROGRAM.into());
    let err = std::process::Command::new("sudo").arg("--").arg(exe).args(std::env::args_os().skip(1)).exec();
    format!("cannot run sudo: {}", err)
}

fn run(cli: Cli) -> Result<(), String> {
    let cmd = cli.cmd.unwrap_or(Cmd::List);
    let paths = Paths::default();
    let privileged = matches!(
        cmd,
        Cmd::Start { .. }
            | Cmd::Stop { .. }
            | Cmd::Restart { .. }
            | Cmd::Reload { .. }
            | Cmd::Run { .. }
            | Cmd::Setup { .. }
            | Cmd::Install { .. }
            | Cmd::Remove { .. }
            | Cmd::Secret { .. }
            | Cmd::WebToken
    );
    // Run by systemd: as root, except _exec (the stack's user).
    let internal = matches!(
        cmd,
        Cmd::BeforeStart { .. }
            | Cmd::ComposeUp { .. }
            | Cmd::ComposeDown { .. }
            | Cmd::Stopped { .. }
            | Cmd::Ran { .. }
            | Cmd::ReloadStep { .. }
            | Cmd::Monitor { .. }
            | Cmd::MonitorStop { .. }
            | Cmd::Regen
            | Cmd::Prerm
            | Cmd::WebHelper
    );
    if !is_root() {
        if privileged {
            return Err(as_root());
        }
        if internal {
            return Err("this is run by systemd, as root".into());
        }
    }
    match cmd {
        Cmd::List => {
            print!("{}", commands::list(&paths));
            Ok(())
        }
        Cmd::Status { name } => commands::status(&paths, &name),
        Cmd::Start { name } => commands::start(&paths, &name),
        Cmd::Stop { name, force } => commands::stop(&paths, &name, force),
        Cmd::Restart { name } => commands::restart(&paths, &name),
        Cmd::Reload { name } => commands::reload(&paths, &name),
        Cmd::Logs { name, monitor, args } => commands::logs(&paths, &name, monitor, &args),
        Cmd::Run { name } => commands::run_now(&paths, &name),
        Cmd::Setup { name } => commands::setup(&paths, &name),
        Cmd::Install { name, file, dir } => {
            let src = match (file, dir) {
                (Some(f), _) => Source::File(f),
                (_, Some(d)) => Source::Dir(d),
                _ => Source::Stdin,
            };
            install::install(&paths, &name, src)
        }
        Cmd::Remove { name, force, purge } => commands::remove(&paths, &name, force, purge),
        Cmd::Secret { name, secret: None, .. } => secret::list(&paths, &name),
        Cmd::Secret { name, secret: Some(s), remove: false } => secret::set(&paths, &name, &s),
        Cmd::Secret { name, secret: Some(s), remove: true } => secret::remove(&paths, &name, &s),
        Cmd::Check { dir } => install::check(&paths, dir.as_deref()),
        Cmd::Doctor => match doctor::doctor(&paths) {
            0 => Ok(()),
            n => Err(format!("{} warning{}", n, if n == 1 { "" } else { "s" })),
        },
        Cmd::Web { listen } => web::run(&listen),
        Cmd::WebToken => web::new_token(&paths),
        Cmd::WebHelper => web::helper(&paths),
        Cmd::BeforeStart { name } => steps::before_start(&paths, &name),
        Cmd::ComposeUp { name } => steps::compose_up(&paths, &name),
        Cmd::ComposeDown { name } => steps::compose_down(&paths, &name),
        Cmd::Stopped { name } => steps::stopped(&paths, &name),
        Cmd::Exec { name } => steps::exec(&paths, &name),
        Cmd::Ran { name } => steps::ran(&paths, &name),
        Cmd::ReloadStep { name } => steps::reload(&paths, &name),
        Cmd::Monitor { name } => monitor::run(&paths, &name),
        Cmd::MonitorStop { name } => monitor::stop(&paths, &name),
        Cmd::State { name } => {
            println!("{}", state::word(&paths, &name));
            Ok(())
        }
        Cmd::Regen => {
            let n = steps::regen(&paths);
            if n > 0 {
                println!("casebmc-server: {} unit files written again", n);
                systemd::daemon_reload()?;
            }
            Ok(())
        }
        Cmd::Prerm => {
            steps::prerm(&paths);
            Ok(())
        }
    }
}

pub fn main() -> i32 {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("casebmc-server: {}", e);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn arguments() {
        Cli::command().debug_assert();
        let c = Cli::try_parse_from(["casebmc-server", "logs", "dns", "-f", "-n", "5"]).unwrap();
        assert!(matches!(c.cmd, Some(Cmd::Logs { ref args, monitor: false, .. }) if args == &["-f", "-n", "5"]));
        assert!(Cli::try_parse_from(["casebmc-server"]).unwrap().cmd.is_none());
        assert!(Cli::try_parse_from(["casebmc-server", "install", "x", "--file", "a", "--dir", "b"]).is_err());
        assert!(Cli::try_parse_from(["casebmc-server", "secret", "x", "--remove"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["casebmc-server", "secret", "x", "api", "--remove"]).unwrap().cmd,
            Some(Cmd::Secret { secret: Some(_), remove: true, .. })
        ));
        assert!(matches!(
            Cli::try_parse_from(["casebmc-server", "stop", "x", "--force"]).unwrap().cmd,
            Some(Cmd::Stop { force: true, .. })
        ));
    }
}
