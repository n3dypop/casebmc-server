use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_casebmc-server")).args(args).output().expect("spawn binary")
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn unknown_subcommand_is_rejected() {
    let o = run(&["frobnicate"]);
    assert_eq!(o.status.code(), Some(2));
    let e = stderr(&o);
    assert!(e.contains("unrecognized subcommand"), "{e}");
    assert!(e.contains("frobnicate"), "{e}");
}

#[test]
fn unknown_flag_is_rejected() {
    let o = run(&["stop", "web", "--bogus-flag"]);
    assert_eq!(o.status.code(), Some(2));
    let e = stderr(&o);
    assert!(e.contains("unexpected argument"), "{e}");
    assert!(e.contains("--bogus-flag"), "{e}");
}

#[test]
fn missing_value_for_option_is_rejected() {
    let o = run(&["web", "--listen"]);
    assert_eq!(o.status.code(), Some(2));
    let e = stderr(&o);
    assert!(e.contains("--listen"), "{e}");
    assert!(e.contains("value"), "{e}");
}

#[test]
fn missing_stack_name_is_rejected() {
    let o = run(&["status"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("<NAME>"), "{}", stderr(&o));
}

#[test]
fn conflicting_install_sources_are_rejected() {
    let o = run(&["install", "x", "--file", "a", "--dir", "b"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("cannot be used with"), "{}", stderr(&o));
}

#[test]
fn remove_without_secret_name_is_rejected() {
    let o = run(&["secret", "x", "--remove"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("required"), "{}", stderr(&o));
}

#[test]
fn subcommand_help_shows_its_usage() {
    let o = run(&["stop", "--help"]);
    assert_eq!(o.status.code(), Some(0));
    let s = stdout(&o);
    assert!(s.contains("Usage: casebmc-server stop"), "{s}");
    assert!(s.contains("--force"), "{s}");
    assert!(s.contains("critical"), "{s}");
}

#[test]
fn top_level_help_lists_commands_but_not_hidden_ones() {
    let o = run(&["--help"]);
    assert_eq!(o.status.code(), Some(0));
    let s = stdout(&o);
    assert!(s.contains("doctor"), "{s}");
    assert!(s.contains("web-token"), "{s}");
    assert!(!s.contains("_before-start"), "{s}");
}

#[test]
fn version_flag_prints_package_version() {
    let o = run(&["--version"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o).trim(), format!("casebmc-server {}", env!("CARGO_PKG_VERSION")));
}
