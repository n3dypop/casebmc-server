//! casebmc-server: the stacks of a small home server, started by systemd and
//! watched by monitors whose states casebmc shows. The README tells how it
//! is used; here is where each part is.
//!
//! - [`cli`]: the commands and their arguments;
//! - [`stack`]: a stack is a directory with a `stack.toml`;
//! - [`install`]: receives a stack (a tar from `stack-push`) and puts it in place;
//! - [`units`]: the systemd units written for a stack;
//! - [`commands`]: start, stop, logs and the rest;
//! - [`steps`]: what those units run;
//! - [`monitor`]: checks a stack and runs its `on_up` / `on_down`;
//! - [`state`]: the state file casebmc reads;
//! - [`doctor`]: checks the host;
//! - [`web`]: the dashboard, and its helper that runs as root;
//! - [`docker`], [`systemd`] (over [`dbus`]), [`util`], [`paths`]: the rest.

mod cli;
mod commands;
mod dbus;
mod docker;
mod doctor;
mod install;
mod monitor;
mod paths;
mod secret;
mod stack;
mod state;
mod steps;
mod systemd;
mod units;
mod util;
mod web;

fn main() {
    std::process::exit(cli::main());
}
