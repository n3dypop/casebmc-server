//! `install`: receives a stack (a tar, as `stack-push` sends it, or a
//! directory on this machine), checks it, and puts it in
//! `/etc/casebmc-server/stacks/<name>/` with its units.
//!
//! The files are updated in place (directories keep their identity, so a
//! container that mounts one sees the new files), files the new version no
//! longer has are removed, and modes are set here: files under `bin/` and
//! files sent executable get 0755, the rest 0644. Only regular files and
//! directories are taken; no links, no `..`, no absolute paths.
//!
//! A new stack runs its `setup` and starts. A stack already there keeps
//! running: its monitor restarts with new settings at once (handing over
//! without `on_down`), and `install` says what applies the rest (restart
//! or reload). A stack still run by casebmc-server 0.x (`casebmc-stack@`)
//! is taken over: its old units go, and the new monitor begins `up` when
//! the old one was. (Kept while hosts still have 0.x stacks.)

use crate::commands;
use crate::paths::Paths;
use crate::stack::{self, Mode, Spec, Stack};
use crate::state;
use crate::steps;
use crate::systemd;
use crate::units::{self, main_target, monitor_unit};
use crate::util::{have, make_dir, random_hex, run_captured, run_shown, stdin_is_tty};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const MAX_ENTRIES: usize = 2000;
const MAX_FILE: u64 = 8 << 20;
const MAX_TOTAL: u64 = 32 << 20;

pub enum Source {
    Stdin,
    File(PathBuf),
    Dir(PathBuf),
}

/// One file or directory of a stack as received.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    /// None for a directory.
    pub data: Option<Vec<u8>>,
    pub executable: bool,
}

impl Entry {
    pub fn mode(&self) -> u32 {
        match self.data {
            None => 0o755,
            Some(_) if self.executable || self.path.starts_with("bin") => 0o755,
            Some(_) => 0o644,
        }
    }
}

/// A relative path made only of plain names; `None` for `.`.
fn clean_path(p: &Path) -> Result<Option<PathBuf>, String> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => return Err(format!("{}: only relative paths without .. are taken", p.display())),
        }
    }
    Ok((!out.as_os_str().is_empty()).then_some(out))
}

struct Budget {
    entries: usize,
    total: u64,
}

impl Budget {
    fn take(&mut self, path: &Path, size: u64) -> Result<(), String> {
        self.entries += 1;
        self.total += size;
        if self.entries > MAX_ENTRIES {
            return Err(format!("more than {} files", MAX_ENTRIES));
        }
        if size > MAX_FILE {
            return Err(format!("{}: larger than {} MiB", path.display(), MAX_FILE >> 20));
        }
        if self.total > MAX_TOTAL {
            return Err(format!("larger than {} MiB in all", MAX_TOTAL >> 20));
        }
        Ok(())
    }
}

/// The entries of a tar.
pub fn read_tar<R: Read>(r: R) -> Result<Vec<Entry>, String> {
    let mut a = tar::Archive::new(r);
    let mut out = Vec::new();
    let mut budget = Budget { entries: 0, total: 0 };
    for e in a.entries().map_err(|e| format!("reading the tar: {}", e))? {
        let mut e = e.map_err(|e| format!("reading the tar: {}", e))?;
        let raw = e.path().map_err(|e| format!("reading the tar: {}", e))?.into_owned();
        let kind = e.header().entry_type();
        let Some(path) = clean_path(&raw)? else { continue };
        if kind.is_dir() {
            budget.take(&path, 0)?;
            out.push(Entry { path, data: None, executable: false });
        } else if kind.is_file() {
            budget.take(&path, e.size())?;
            let executable = e.header().mode().map(|m| m & 0o111 != 0).unwrap_or(false);
            let mut data = Vec::new();
            e.read_to_end(&mut data).map_err(|err| format!("{}: {}", path.display(), err))?;
            out.push(Entry { path, data: Some(data), executable });
        } else if kind.is_pax_global_extensions() {
            continue;
        } else {
            return Err(format!("{}: only files and directories are taken (no links)", path.display()));
        }
    }
    Ok(out)
}

/// The entries of a directory on this machine.
pub fn read_tree(dir: &Path) -> Result<Vec<Entry>, String> {
    fn walk(root: &Path, rel: &Path, out: &mut Vec<Entry>, budget: &mut Budget) -> Result<(), String> {
        let here = root.join(rel);
        let mut names: Vec<_> = fs::read_dir(&here).map_err(|e| format!("{}: {}", here.display(), e))?.filter_map(|e| e.ok()).collect();
        names.sort_by_key(|e| e.file_name());
        for e in names {
            let path = rel.join(e.file_name());
            let meta = fs::symlink_metadata(e.path()).map_err(|err| format!("{}: {}", path.display(), err))?;
            if meta.is_dir() {
                budget.take(&path, 0)?;
                out.push(Entry { path: path.clone(), data: None, executable: false });
                walk(root, &path, out, budget)?;
            } else if meta.is_file() {
                budget.take(&path, meta.len())?;
                let data = fs::read(e.path()).map_err(|err| format!("{}: {}", path.display(), err))?;
                out.push(Entry { path, data: Some(data), executable: meta.permissions().mode() & 0o111 != 0 });
            } else {
                return Err(format!("{}: only files and directories are taken (no links)", path.display()));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, Path::new(""), &mut out, &mut Budget { entries: 0, total: 0 })?;
    Ok(out)
}

/// Scripts with Windows line endings fail with an unclear error
/// (`/bin/sh^M: not found`): refuse them.
pub fn crlf_scripts(entries: &[Entry]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.data.as_ref().is_some_and(|d| d.starts_with(b"#!") && d.windows(2).any(|w| w == b"\r\n")))
        .map(|e| e.path.display().to_string())
        .collect()
}

/// Writes the entries into the empty directory `dir`.
pub fn unpack(entries: &[Entry], dir: &Path) -> Result<(), String> {
    for e in entries {
        let p = dir.join(&e.path);
        let r = match &e.data {
            None => fs::create_dir_all(&p),
            Some(d) => p.parent().map_or(Ok(()), fs::create_dir_all).and_then(|_| fs::write(&p, d)),
        };
        r.and_then(|_| fs::set_permissions(&p, fs::Permissions::from_mode(e.mode()))).map_err(|err| format!("{}: {}", p.display(), err))?;
    }
    Ok(())
}

/// What `sync` changed.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }

    pub fn all(&self) -> impl Iterator<Item = &String> {
        self.added.iter().chain(&self.changed).chain(&self.removed)
    }
}

fn files_of(dir: &Path) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>), String> {
    let mut files = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    fn walk(root: &Path, rel: &Path, files: &mut BTreeSet<PathBuf>, dirs: &mut BTreeSet<PathBuf>) -> std::io::Result<()> {
        for e in fs::read_dir(root.join(rel))? {
            let e = e?;
            let p = rel.join(e.file_name());
            if fs::symlink_metadata(e.path())?.is_dir() {
                dirs.insert(p.clone());
                walk(root, &p, files, dirs)?;
            } else {
                files.insert(p);
            }
        }
        Ok(())
    }
    if dir.is_dir() {
        walk(dir, Path::new(""), &mut files, &mut dirs).map_err(|e| format!("{}: {}", dir.display(), e))?;
    }
    Ok((files, dirs))
}

/// Makes `to` hold what `from` holds, in place.
pub fn sync(from: &Path, to: &Path) -> Result<Changes, String> {
    let err = |p: &Path, e: std::io::Error| format!("{}: {}", p.display(), e);
    let (new_files, new_dirs) = files_of(from)?;
    let (old_files, old_dirs) = files_of(to)?;
    let mut ch = Changes::default();
    make_dir(to, 0o755).map_err(|e| err(to, e))?;
    // What is a file in one and a directory in the other goes first.
    for f in old_files.iter().filter(|f| new_dirs.contains(*f)) {
        fs::remove_file(to.join(f)).map_err(|e| err(&to.join(f), e))?;
    }
    for d in old_dirs.iter().rev().filter(|d| new_files.contains(*d)) {
        fs::remove_dir_all(to.join(d)).map_err(|e| err(&to.join(d), e))?;
    }
    for d in &new_dirs {
        let p = to.join(d);
        if !p.is_dir() {
            fs::create_dir_all(&p).map_err(|e| err(&p, e))?;
        }
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).map_err(|e| err(&p, e))?;
    }
    for f in &new_files {
        let (src, dst) = (from.join(f), to.join(f));
        let data = fs::read(&src).map_err(|e| err(&src, e))?;
        let mode = fs::metadata(&src).map_err(|e| err(&src, e))?.permissions().mode() & 0o777;
        let same = fs::symlink_metadata(&dst).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o777 == mode)
            && fs::read(&dst).is_ok_and(|d| d == data);
        if same {
            continue;
        }
        let existed = old_files.contains(f);
        crate::util::atomic_write(&dst, &data, mode).map_err(|e| err(&dst, e))?;
        if existed {
            ch.changed.push(f.display().to_string());
        } else {
            ch.added.push(f.display().to_string());
        }
    }
    for f in old_files.iter().filter(|f| !new_files.contains(*f) && !new_dirs.contains(*f)) {
        let p = to.join(f);
        if fs::symlink_metadata(&p).is_ok() {
            fs::remove_file(&p).map_err(|e| err(&p, e))?;
        }
        ch.removed.push(f.display().to_string());
    }
    for d in old_dirs.iter().rev().filter(|d| !new_dirs.contains(*d) && !new_files.contains(*d)) {
        let p = to.join(d);
        if p.is_dir() {
            fs::remove_dir_all(&p).map_err(|e| err(&p, e))?;
        }
    }
    Ok(ch)
}

/// Whether `docker compose` runs here.
fn compose_available() -> bool {
    have("docker") && {
        let mut c = Command::new("docker");
        c.args(["compose", "version"]);
        run_captured(c, Duration::from_secs(20)).ok
    }
}

/// Checks a stack in `dir` beyond its `stack.toml`: the compose file
/// (`docker compose config`) and the schedule (`systemd-analyze calendar`),
/// when those programs are here.
pub fn deep_check(s: &Stack) -> Result<(), String> {
    if s.mode() == Mode::Compose && compose_available() {
        let mut c = Command::new("docker");
        c.args(["compose", "--project-name", "check"]).arg("--project-directory").arg(&s.dir).arg("-f").arg(s.dir.join("compose.yaml"));
        // Without interpolation: ENV_FILE is written only at start.
        c.args(["config", "--quiet", "--no-interpolate"]);
        let o = run_captured(c, Duration::from_secs(60));
        if !o.ok {
            return Err(format!("compose.yaml: {}", o.message));
        }
    }
    if let Some(when) = &s.spec.schedule {
        if have("systemd-analyze") {
            let mut c = Command::new("systemd-analyze");
            c.args(["calendar", &stack::on_calendar(when)]);
            let o = run_captured(c, Duration::from_secs(10));
            if !o.ok {
                return Err(format!("schedule `{}`: {}", when, o.message));
            }
        }
    }
    Ok(())
}

/// Removes a directory when dropped.
#[derive(Debug)]
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Reads and checks a stack: its entries unpacked into a temporary
/// directory under `work`.
fn receive(work: &Path, name: &str, entries: &[Entry]) -> Result<(TempDir, Stack), String> {
    let crlf = crlf_scripts(entries);
    if !crlf.is_empty() {
        return Err(format!("{}: Windows line endings (CRLF); save them with LF", crlf.join(", ")));
    }
    make_dir(work, 0o700).map_err(|e| format!("{}: {}", work.display(), e))?;
    let tmp = TempDir(work.join(format!("{}.{}", name, random_hex())));
    fs::create_dir(&tmp.0).map_err(|e| format!("{}: {}", tmp.0.display(), e))?;
    unpack(entries, &tmp.0)?;
    let s = Stack::from_dir(name, &tmp.0).map_err(|e| e.replace(&tmp.0.display().to_string(), name))?;
    Ok((tmp, s))
}

/// The units and wants link of casebmc-server 0.x for a stack.
fn old_units(name: &str) -> (String, String) {
    (format!("casebmc-stack@{}.service", name), format!("casebmc-stack-monitor@{}.service", name))
}

/// Takes the stack over from casebmc-server 0.x (`casebmc-stack@<name>`),
/// if that still runs it: its units stop (their programs are gone, so no
/// `compose down` and no `ON_DOWN`) and the new monitor will begin `up`
/// when the old one was. Returns whether it did.
fn take_over_old(paths: &Paths, name: &str) -> Result<bool, String> {
    let (old_stack, old_monitor) = old_units(name);
    let link = paths.units.join("multi-user.target.wants").join(&old_stack);
    let known = systemd::system(&old_stack).is_active() || systemd::system(&old_monitor).is_active() || fs::symlink_metadata(&link).is_ok();
    if !known {
        return Ok(false);
    }
    if Path::new("/usr/sbin/casebmc-stack").exists() {
        return Err("casebmc-stack (casebmc-server 0.x) is still installed; it cannot be taken over".into());
    }
    println!("{}: taking over from {} (casebmc-server 0.x)", name, old_stack);
    let was_up = state::word(paths, name) == "up";
    for u in [&old_monitor, &old_stack] {
        let t = systemd::system(u);
        let _ = t.stop();
        t.reset_failed();
    }
    let _ = fs::remove_file(&link);
    if was_up && state::hand_over_up(paths, name) {
        println!("{}: was up; the new monitor goes on from there", name);
    }
    Ok(true)
}

/// What an update of an installed stack needs, from what changed.
#[derive(Debug, Default, PartialEq)]
pub struct Needs {
    /// The monitor's settings changed: it restarts (handing over, if up).
    pub monitor: bool,
    /// The stack itself changed: a restart (or its reload) applies it.
    pub stack: bool,
    /// Its reload is enough (only its files changed, not how it runs).
    pub reload: bool,
    /// Its setup changed, and may need running again.
    pub setup: bool,
}

/// The settings the stack itself runs with: those only the monitor
/// uses, and `setup`, left out.
fn own_settings(s: &Spec) -> Spec {
    Spec {
        description: String::new(),
        label: String::new(),
        setup: None,
        check: None,
        on_up: None,
        on_down: None,
        info: None,
        info_interval: 0,
        interval: 0,
        up_after: 0,
        down_after: 0,
        restart_after: 0,
        critical: false,
        links: Default::default(),
        ..s.clone()
    }
}

/// Whether casebmc-server runs the stack: its unit (or timer), or for a
/// unit stack, which only watches its unit, the monitor.
fn running(s: &Stack) -> bool {
    match s.mode() {
        Mode::Unit => systemd::system(&monitor_unit(&s.name)).is_active(),
        _ => main_target(s).is_active(),
    }
}

/// Says which secrets `secrets.example` names are not on this machine,
/// and how to put a missing one there.
fn note_secrets(paths: &Paths, s: &Stack) {
    for m in s.missing_secrets(paths) {
        if m.required {
            println!("{}: secret `{}` is missing; set it with `sudo casebmc-server secret {} {}`", s.name, m.name, s.name, m.name);
        } else {
            println!("{}: secret `{}` is not set (optional)", s.name, m.name);
        }
    }
}

/// Whether `file` is the script a command starts with (`bin/info` for
/// `info = "info --x"` or `"bin/info"`).
fn runs(cmd: &Option<String>, file: &str) -> bool {
    let first = cmd.as_deref().and_then(|c| c.split_whitespace().next()).unwrap_or("");
    !first.is_empty() && (file == first || file.strip_prefix("bin/") == Some(first))
}

pub fn needs(name: &str, old: Option<&Spec>, new: &Spec, ch: &Changes, changed_units: &[String]) -> Needs {
    let toml_changed = ch.all().any(|f| f == stack::FILE);
    // A script only the monitor runs is read again at its next run.
    let monitor_only = |f: &str| {
        [&new.check, &new.on_up, &new.on_down, &new.info].iter().any(|c| runs(c, f))
            && ![&new.exec, &new.before_start, &new.reload].iter().any(|c| runs(c, f))
    };
    // secrets.example holds names only; nothing runs it.
    let files_changed = ch.all().any(|f| f != stack::FILE && f != stack::SECRETS_FILE && !monitor_only(f));
    let settings_changed = toml_changed && old.is_none_or(|o| own_settings(o) != own_settings(new));
    let units_changed = changed_units.iter().any(|u| *u != monitor_unit(name));
    let setup_changed = new.setup.is_some() && (old.is_some_and(|o| o.setup != new.setup) || ch.all().any(|f| runs(&new.setup, f)));
    Needs {
        monitor: toml_changed || changed_units.contains(&monitor_unit(name)),
        stack: files_changed || settings_changed || units_changed,
        // A reload cannot apply how the stack runs, nor a new compose.yaml.
        reload: new.reload.is_some() && files_changed && !settings_changed && !units_changed && !ch.all().any(|f| f == "compose.yaml"),
        setup: setup_changed,
    }
}

pub fn install(paths: &Paths, name: &str, src: Source) -> Result<(), String> {
    if !stack::is_stack_name(name) {
        return Err(format!("`{}` is not a stack name (1-32 of a-z, 0-9, _ and -, beginning with a letter or digit)", name));
    }
    let entries = match src {
        Source::Stdin if stdin_is_tty() => {
            return Err("install reads a tar on standard input (what stack-push sends); or give --dir or --file".into())
        }
        Source::Stdin => read_tar(std::io::stdin().lock())?,
        Source::File(p) => read_tar(fs::File::open(&p).map_err(|e| format!("{}: {}", p.display(), e))?)?,
        Source::Dir(p) => read_tree(&p)?,
    };
    let (tmp, new) = receive(&paths.work(), name, &entries)?;
    deep_check(&new)?;

    let target = paths.stack(name);
    let existed = target.join(stack::FILE).is_file();
    let old = if existed { Stack::from_dir(name, &target).ok() } else { None };
    // A stack running in another shape (only a unit stack can be: others
    // are stopped first) starts again in the new one.
    let mut watch_again = false;
    if existed {
        let same_shape = old.as_ref().is_some_and(|o| o.mode() == new.mode() && main_target(o) == main_target(&new));
        if !same_shape {
            watch_again = old.as_ref().is_some_and(running);
            if let Some(o) = &old {
                if main_target(o).is_active() && o.mode() != Mode::Unit {
                    return Err(format!(
                        "{} runs as a {} stack; stop it (casebmc-server stop {}) before making it a {} one",
                        name,
                        o.mode().word(),
                        name,
                        new.mode().word()
                    ));
                }
            }
            // Units of the old shape must not stay enabled.
            for u in units::all_units(name) {
                let _ = systemd::system(&u).disable_and_stop();
            }
        }
    }
    let migrated = take_over_old(paths, name)?;

    make_dir(&paths.stacks(), 0o755).map_err(|e| format!("{}: {}", paths.stacks().display(), e))?;
    steps::make_dirs(paths, &new)?;
    let ch = sync(&tmp.0, &target)?;
    drop(tmp);
    let s = Stack::load(paths, name)?;
    let changed_units = units::write(&paths.units, &s).map_err(|e| format!("writing the units: {}", e))?;
    if !changed_units.is_empty() {
        systemd::daemon_reload()?;
    }
    note_secrets(paths, &s);

    if !existed {
        println!("{}: installed ({}, {} files)", name, s.mode().word(), entries.iter().filter(|e| e.data.is_some()).count());
        if let Some(cmd) = &s.spec.setup {
            println!("{}: setup: {}", name, cmd);
            run_shown(s.sh(paths, cmd), "setup").map_err(|e| {
                format!(
                    "{}; {} is installed but not started: fix it, then `casebmc-server setup {}` and `casebmc-server start {}`",
                    e, name, name, name
                )
            })?;
        }
        commands::start(paths, name)?;
        println!("{}: started", name);
        return Ok(());
    }
    if ch.is_empty() && changed_units.is_empty() && !migrated {
        println!("{}: no changes", name);
        return Ok(());
    }
    for (what, list) in [("added", &ch.added), ("changed", &ch.changed), ("removed", &ch.removed)] {
        if !list.is_empty() {
            println!("{}: {} {}", name, what, list.join(", "));
        }
    }
    if migrated {
        commands::start(paths, name)?;
        println!("{}: started by casebmc-server", name);
        return Ok(());
    }
    if watch_again {
        commands::start(paths, name)?;
        println!("{}: started as {}", name, main_target(&s).describe());
        return Ok(());
    }
    let n = needs(name, old.as_ref().map(|o| &o.spec), &s.spec, &ch, &changed_units);
    if n.setup {
        println!("{}: setup changed; `casebmc-server setup {}` runs it again", name, name);
    }
    let monitor = systemd::system(&monitor_unit(name));
    if n.monitor && monitor.is_active() {
        if monitor.try_restart().is_ok() {
            println!("{}: the monitor restarted with the new settings", name);
        } else {
            println!("{}: the monitor did not restart (casebmc-server logs {} --monitor)", name, name);
        }
    }
    if !running(&s) {
        println!("{}: not running; `casebmc-server start {}` starts it", name, name);
    } else if n.stack {
        match s.mode() {
            Mode::Schedule => println!("{}: the next run uses it", name),
            _ if n.reload => {
                println!("{}: still running the old version; `casebmc-server reload {}` or `restart {}` applies it", name, name, name)
            }
            _ => println!("{}: still running the old version; `casebmc-server restart {}` applies it", name, name),
        }
    }
    Ok(())
}

/// `check`: a stack directory here (a template too), or every installed one.
pub fn check(paths: &Paths, dir: Option<&Path>) -> Result<(), String> {
    let mut bad = Vec::new();
    let mut checked = 0;
    let mut one = |name: &str, dir: &Path| {
        checked += 1;
        let r = read_tree(dir)
            .and_then(|e| {
                let c = crlf_scripts(&e);
                if c.is_empty() {
                    Ok(())
                } else {
                    Err(format!("{}: Windows line endings (CRLF)", c.join(", ")))
                }
            })
            .and_then(|_| Stack::from_dir(name, dir))
            .and_then(|s| deep_check(&s).map(|_| s));
        match r {
            Ok(s) => println!("{}: ok ({})", name, s.mode().word()),
            Err(e) => {
                println!("{}: {}", name, e);
                bad.push(name.to_string());
            }
        }
    };
    match dir {
        Some(d) => {
            let d = fs::canonicalize(d).map_err(|e| format!("{}: {}", d.display(), e))?;
            let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
            if !stack::is_stack_name(&name) && !stack::is_template_name(&name) {
                return Err(format!("`{}` is not a stack name", name));
            }
            one(&name, &d);
        }
        None => {
            for n in stack::names(paths) {
                one(&n, &paths.stack(&n));
            }
        }
    }
    if bad.is_empty() {
        if checked == 0 {
            println!("no stacks in {}", paths.stacks().display());
        }
        Ok(())
    } else {
        Err(format!("problems in {}", bad.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_of(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (p, d, mode) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(d.len() as u64);
            h.set_mode(*mode);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            b.append_data(&mut h, p, *d).unwrap();
        }
        b.into_inner().unwrap()
    }

    #[test]
    fn tars_are_taken_with_care() {
        let t = tar_of(&[
            ("./stack.toml", b"kind = \"local\"\nexec = \"bin/run\"\n", 0o644),
            ("bin/run", b"#!/bin/sh\n", 0o644),
            ("a/b.txt", b"x", 0o755),
        ]);
        let e = read_tar(&t[..]).unwrap();
        assert_eq!(
            e.iter().map(|e| (e.path.display().to_string(), e.mode())).collect::<Vec<_>>(),
            [("stack.toml".to_string(), 0o644), ("bin/run".to_string(), 0o755), ("a/b.txt".to_string(), 0o755)]
        );
        // Links and paths out of the stack are refused.
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "x", "/etc/shadow").unwrap();
        assert!(read_tar(&b.into_inner().unwrap()[..]).unwrap_err().contains("no links"));
        assert!(clean_path(Path::new("../x")).is_err());
        assert!(clean_path(Path::new("/x")).is_err());
        assert_eq!(clean_path(Path::new("./")).unwrap(), None);
        let crlf = [Entry { path: "bin/x".into(), data: Some(b"#!/bin/sh\r\necho\r\n".to_vec()), executable: true }];
        assert_eq!(crlf_scripts(&crlf), ["bin/x"]);
    }

    #[test]
    fn sync_updates_in_place() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        let e = |p: &str, data: Option<&[u8]>| Entry { path: p.into(), data: data.map(|d| d.to_vec()), executable: false };
        fs::create_dir(&a).unwrap();
        unpack(&[e("conf", None), e("conf/x", Some(b"1")), e("keep", Some(b"k")), e("old", Some(b"o"))], &a).unwrap();
        let ch = sync(&a, &b).unwrap();
        assert_eq!(ch.added.len(), 3);
        let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&fs::metadata(p).unwrap());
        let conf_ino = ino(&b.join("conf"));
        let a2 = d.path().join("a2");
        fs::create_dir(&a2).unwrap();
        unpack(&[e("conf", None), e("conf/x", Some(b"2")), e("keep", Some(b"k")), e("bin", None), e("bin/new", Some(b"n"))], &a2).unwrap();
        let ch = sync(&a2, &b).unwrap();
        assert_eq!(ch, Changes { added: vec!["bin/new".into()], changed: vec!["conf/x".into()], removed: vec!["old".into()] });
        assert_eq!(fs::read(b.join("conf/x")).unwrap(), b"2");
        assert_eq!(fs::metadata(b.join("bin/new")).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!b.join("old").exists());
        // The directory is the same one (a container mounting it sees the change).
        assert_eq!(ino(&b.join("conf")), conf_ino);
        assert!(sync(&a2, &b).unwrap().is_empty());
        // A file becoming a directory, and the other way round.
        let a3 = d.path().join("a3");
        fs::create_dir(&a3).unwrap();
        unpack(&[e("conf", Some(b"f")), e("keep", None), e("keep/y", Some(b"y"))], &a3).unwrap();
        sync(&a3, &b).unwrap();
        assert_eq!(fs::read(b.join("conf")).unwrap(), b"f");
        assert_eq!(fs::read(b.join("keep/y")).unwrap(), b"y");
        assert!(!b.join("bin").exists());
    }

    #[test]
    fn what_an_update_needs() {
        let spec = |t: &str| {
            Spec::parse(&format!("kind = \"local\"\nexec = \"bin/run\"\nreload = \"bin/reload\"\nsetup = \"setup --x\"\n{}", t)).unwrap()
        };
        let ch = |files: &[&str]| Changes { changed: files.iter().map(|f| f.to_string()).collect(), ..Default::default() };
        let mon = vec![monitor_unit("web")];
        let both = vec![units::stack_unit("web"), monitor_unit("web")];
        // Only the monitor's settings: the monitor restarts, the stack needs nothing.
        assert_eq!(
            needs("web", Some(&spec("")), &spec("interval = 5\non_up = \"x\""), &ch(&["stack.toml"]), &mon),
            Needs { monitor: true, ..Default::default() }
        );
        // Its files: a reload is enough.
        assert_eq!(
            needs("web", Some(&spec("")), &spec(""), &ch(&["conf/a"]), &[]),
            Needs { stack: true, reload: true, ..Default::default() }
        );
        // But not for a new compose.yaml.
        assert!(!needs("web", Some(&spec("")), &spec(""), &ch(&["compose.yaml"]), &[]).reload);
        // A script only the monitor runs: nothing (read again at its next run).
        let info = spec("info = \"info\"\ncheck = \"bin/probe -q\"");
        assert_eq!(needs("web", Some(&info), &info, &ch(&["bin/info", "bin/probe"]), &[]), Needs::default());
        // Nor the names of its secrets.
        assert_eq!(needs("web", Some(&info), &info, &ch(&["secrets.example"]), &[]), Needs::default());
        // One the stack runs too counts.
        let shared = spec("check = \"run status\"");
        assert!(needs("web", Some(&shared), &shared, &ch(&["bin/run"]), &[]).stack);
        // How it runs: a restart.
        assert_eq!(
            needs("web", Some(&spec("")), &spec("user = \"pi\""), &ch(&["stack.toml", "conf/a"]), &both),
            Needs { monitor: true, stack: true, ..Default::default() }
        );
        // Its setup's script, or the setup itself.
        assert!(needs("web", Some(&spec("")), &spec(""), &ch(&["bin/setup"]), &[]).setup);
        assert!(!needs("web", Some(&spec("")), &spec(""), &ch(&["bin/setupx"]), &[]).setup);
        let other = Spec { setup: Some("other".into()), ..spec("") };
        assert!(needs("web", Some(&spec("")), &other, &ch(&["stack.toml"]), &mon).setup);
    }

    #[test]
    fn received_stacks_are_checked() {
        let d = tempfile::tempdir().unwrap();
        let e = |p: &str, data: &[u8]| Entry { path: p.into(), data: Some(data.to_vec()), executable: false };
        let (tmp, s) = receive(d.path(), "web", &[e("stack.toml", b"kind = \"local\"\nexec = \"x\"\n")]).unwrap();
        assert_eq!(s.mode(), Mode::Exec);
        let p = tmp.0.clone();
        assert!(p.is_dir());
        drop(tmp);
        assert!(!p.exists());
        let err = receive(d.path(), "web", &[e("stack.toml", b"kind = \"compose\"\n")]).unwrap_err();
        assert!(err.starts_with("web/stack.toml: kind = \"compose\" needs a compose.yaml"), "{}", err);
        assert!(receive(d.path(), "web", &[e("x", b"")]).is_err());
        // The tree of a directory reads back the same.
        let src = d.path().join("src");
        unpack(&[Entry { path: "bin".into(), data: None, executable: false }, e("bin/run", b"#!/bin/sh\n")], &{
            fs::create_dir(&src).unwrap();
            src.clone()
        })
        .unwrap();
        let t = read_tree(&src).unwrap();
        assert_eq!(t.len(), 2);
        assert!(t[1].executable);
    }
}
