//! The `secret` command: which of a stack's secrets are on this machine,
//! and putting one there. A value is asked for on the terminal without
//! being shown (or read from standard input), written to the stack's
//! `SECRETS_DIR` (root, 0600) and never printed.

use crate::paths::Paths;
use crate::stack::{self, Secret, Stack, SECRETS_FILE};
use crate::util::{atomic_write, local_datetime, make_dir, stdin_is_tty};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::UNIX_EPOCH;

/// The longest value read from standard input.
const MAX_INPUT: u64 = 64 * 1024;

/// Lists the stack's secrets: set (and when), missing or optional.
pub fn list(paths: &Paths, name: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let dir = paths.secrets(name);
    let declared = stack::secrets(&s.dir);
    println!("{} ({}):", name, dir.display());
    if declared.is_empty() {
        println!("  no secrets in its {}", SECRETS_FILE);
    }
    for d in &declared {
        let state = match std::fs::metadata(dir.join(&d.name)) {
            Ok(m) => {
                let when = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|t| local_datetime(t.as_secs()));
                format!("set {}", when.unwrap_or_default())
            }
            Err(_) if d.required => "MISSING".into(),
            Err(_) => "not set (optional)".into(),
        };
        let keys = if d.keys.is_empty() { String::new() } else { format!("  ({})", d.keys.join(", ")) };
        println!("  {:<20} {}{}", d.name, state, keys);
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if !n.starts_with('.') && !declared.iter().any(|d| d.name == n) {
                println!("  {:<20} set, not in {}", n, SECRETS_FILE);
            }
        }
    }
    println!("set one: sudo casebmc-server secret {} <secret>", name);
    Ok(())
}

fn declared(s: &Stack, secret: &str) -> Result<Secret, String> {
    stack::secrets(&s.dir)
        .into_iter()
        .find(|d| d.name == secret)
        .ok_or_else(|| format!("`{}` is not in {}'s {}", secret, s.name, SECRETS_FILE))
}

/// Puts a secret on this machine: asked for on the terminal, or read from
/// standard input (`KEY=value` lines for a secret with keys).
pub fn set(paths: &Paths, name: &str, secret: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let d = declared(&s, secret)?;
    let text = if stdin_is_tty() {
        ask_all(&d)?
    } else {
        let mut t = String::new();
        io::stdin().take(MAX_INPUT + 1).read_to_string(&mut t).map_err(|e| format!("standard input: {}", e))?;
        if t.len() as u64 > MAX_INPUT {
            return Err(format!("standard input: more than {} bytes", MAX_INPUT));
        }
        t
    };
    let content = content_of(&d, &text)?;
    let dir = paths.secrets(name);
    if !dir.is_dir() {
        make_dir(&dir, 0o700).map_err(|e| format!("{}: {}", dir.display(), e))?;
    }
    let file = dir.join(&d.name);
    atomic_write(&file, content.as_bytes(), 0o600).map_err(|e| format!("{}: {}", file.display(), e))?;
    println!("{}: secret `{}` set ({})", name, d.name, file.display());
    println!("the stack's commands read it when they next run; one that reads it only at start needs `casebmc-server restart {}`", name);
    Ok(())
}

/// Removes a secret from this machine.
pub fn remove(paths: &Paths, name: &str, secret: &str) -> Result<(), String> {
    let s = Stack::load(paths, name)?;
    let file = paths.secrets(name).join(secret);
    // Only a name of the stack's secrets, or of a file there.
    if declared(&s, secret).is_err() && (secret.contains('/') || secret.starts_with('.') || !file.is_file()) {
        return Err(format!("{} has no secret `{}`", name, secret));
    }
    match std::fs::remove_file(&file) {
        Ok(()) => {
            println!("{}: secret `{}` removed", name, secret);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(format!("{}: secret `{}` is not set", name, secret)),
        Err(e) => Err(format!("{}: {}", file.display(), e)),
    }
}

/// The file's content: `KEY=value` lines in the order of the keys, or the
/// value alone on one line.
pub fn content_of(d: &Secret, text: &str) -> Result<String, String> {
    if d.keys.is_empty() {
        // Taken as it is (it may begin with `#`), without the line's end.
        let v = text.strip_suffix('\n').unwrap_or(text);
        let v = v.strip_suffix('\r').unwrap_or(v);
        return if v.is_empty() {
            Err(format!("no value given for `{}`", d.name))
        } else if v.contains(['\n', '\r']) {
            Err(format!("`{}` is one value on one line", d.name))
        } else {
            Ok(format!("{}\n", v))
        };
    }
    let lines = text.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.trim().is_empty() && !l.starts_with('#'));
    let mut got: Vec<(&str, &str)> = Vec::new();
    for l in lines {
        let (k, v) = l.split_once('=').ok_or_else(|| format!("`{}`: lines are KEY=value ({})", d.name, d.keys.join(", ")))?;
        if !d.keys.iter().any(|x| x == k) {
            return Err(format!("`{}` has no key `{}` (its keys: {})", d.name, k, d.keys.join(", ")));
        }
        if v.is_empty() {
            return Err(format!("`{}`: {} is empty", d.name, k));
        }
        if got.iter().any(|(g, _)| *g == k) {
            return Err(format!("`{}`: {} is there twice", d.name, k));
        }
        got.push((k, v));
    }
    let mut out = String::new();
    for k in &d.keys {
        let v = got.iter().find(|(g, _)| g == k).ok_or_else(|| format!("`{}`: {} is missing", d.name, k))?.1;
        out.push_str(&format!("{}={}\n", k, v));
    }
    Ok(out)
}

/// Asks for the value, or for each key, on the terminal.
fn ask_all(d: &Secret) -> Result<String, String> {
    let mut tty = File::options().read(true).write(true).open("/dev/tty").map_err(|e| format!("/dev/tty: {}", e))?;
    if d.keys.is_empty() {
        return ask(&mut tty, &format!("{}: ", d.name));
    }
    let mut out = String::new();
    for k in &d.keys {
        out.push_str(&format!("{}={}\n", k, ask(&mut tty, &format!("{} {}: ", d.name, k))?));
    }
    Ok(out)
}

/// The terminal's settings to put back if the user interrupts a question,
/// and the quiet ones to apply again when the question goes on after a
/// stop (the shell puts its own settings back meanwhile).
static mut SAVED: libc::termios = unsafe { std::mem::zeroed() };
static mut QUIET: libc::termios = unsafe { std::mem::zeroed() };
static SAVED_FD: AtomicI32 = AtomicI32::new(-1);
/// The signals that end a question.
const ENDING: [libc::c_int; 4] = [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP];

extern "C" fn put_back(_: libc::c_int) {
    let fd = SAVED_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: tcsetattr and _exit are async-signal-safe; SAVED is
        // written before SAVED_FD is set and not while it is.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const SAVED) };
    }
    // SAFETY: _exit ends the process without running anything else.
    unsafe { libc::_exit(130) };
}

extern "C" fn quiet_again(_: libc::c_int) {
    let fd = SAVED_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: as in put_back, for QUIET.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const QUIET) };
    }
}

/// Reads one line from the terminal without showing it.
fn ask(tty: &mut File, prompt: &str) -> Result<String, String> {
    let fd = tty.as_raw_fd();
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: t is valid for tcgetattr to fill.
    if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
        return Err(format!("the terminal: {}", io::Error::last_os_error()));
    }
    let mut quiet = t;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ECHONL;
    // SAFETY: SAVED_FD is -1 here, so the handlers read neither.
    unsafe {
        SAVED = t;
        QUIET = quiet;
    }
    SAVED_FD.store(fd, Ordering::SeqCst);
    let end = put_back as extern "C" fn(libc::c_int) as libc::sighandler_t;
    let cont = quiet_again as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handlers only call async-signal-safe functions.
    let old: Vec<_> = unsafe { ENDING.iter().map(|&s| libc::signal(s, end)).chain([libc::signal(libc::SIGCONT, cont)]).collect() };
    let _ = tty.write_all(prompt.as_bytes());
    // SAFETY: quiet is a valid termios.
    unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &quiet) };
    let mut line = String::new();
    let r = BufReader::new(&*tty).read_line(&mut line);
    // SAFETY: t is the terminal's settings from tcgetattr.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
    SAVED_FD.store(-1, Ordering::SeqCst);
    // SAFETY: the handlers that were there before.
    for (s, h) in ENDING.iter().chain([&libc::SIGCONT]).zip(old) {
        unsafe { libc::signal(*s, h) };
    }
    match r {
        Ok(0) => Err("no value given".into()),
        // The terminal keeps at most 4095 bytes of a line and drops the rest.
        Ok(n) if n >= 4095 => Err("too long for the terminal; give it on standard input".into()),
        Ok(_) => Ok(line.trim_end_matches(['\r', '\n']).to_string()),
        Err(e) => Err(format!("the terminal: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(keys: &[&str]) -> Secret {
        Secret { name: "s".into(), required: true, keys: keys.iter().map(|k| k.to_string()).collect() }
    }

    #[test]
    fn values_become_the_file() {
        assert_eq!(content_of(&secret(&[]), "tok3n\r\n").unwrap(), "tok3n\n");
        assert_eq!(content_of(&secret(&[]), "#hunter 2").unwrap(), "#hunter 2\n");
        assert!(content_of(&secret(&[]), "\n").unwrap_err().contains("no value"));
        assert!(content_of(&secret(&[]), "a\nb\n").unwrap_err().contains("one value"));
        let k = secret(&["USER", "PASS"]);
        assert_eq!(content_of(&k, "# x\nPASS=p=w d\nUSER=u\n").unwrap(), "USER=u\nPASS=p=w d\n");
        assert!(content_of(&k, "USER=u\n").unwrap_err().contains("PASS is missing"));
        assert!(content_of(&k, "USER=u\nPASS=\n").unwrap_err().contains("PASS is empty"));
        assert!(content_of(&k, "USER=u\nOTHER=x\nPASS=p\n").unwrap_err().contains("no key `OTHER`"));
        assert!(content_of(&k, "USER=u\nUSER=v\nPASS=p\n").unwrap_err().contains("USER is there twice"));
        assert!(content_of(&k, "u p\n").unwrap_err().contains("KEY=value"));
    }

    #[test]
    fn set_list_and_remove() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::under(d.path());
        std::fs::create_dir_all(p.stack("dns")).unwrap();
        std::fs::write(p.stack("dns").join(crate::stack::FILE), "kind = \"local\"\nexec = \"x\"\n").unwrap();
        std::fs::write(p.stack("dns").join(SECRETS_FILE), "token\n").unwrap();
        assert!(set(&p, "dns", "other").unwrap_err().contains("not in dns's secrets.example"));
        assert!(remove(&p, "dns", "token").unwrap_err().contains("is not set"));
        assert!(remove(&p, "dns", "../stacks").unwrap_err().contains("has no secret"));
        list(&p, "dns").unwrap();
    }
}
