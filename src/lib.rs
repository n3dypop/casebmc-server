//! casebmc-server: the stacks of a small home server, started by systemd and
//! watched by monitors whose states casebmc shows.
//!
//! - [`stack`]: a stack is a directory with a `stack.toml`;
//! - [`units`]: the systemd units `install` writes for it;
//! - [`monitor`]: checks a stack and runs its `on_up` / `on_down`;
//! - [`install`]: receives a stack (a tar from `stack-push`) and puts it in place;
//! - [`ctl`]: start, stop, logs and the rest;
//! - [`doctor`]: checks the host.

pub mod cli;
pub mod ctl;
pub mod doctor;
pub mod install;
pub mod monitor;
pub mod paths;
pub mod stack;
pub mod units;
pub mod util;
