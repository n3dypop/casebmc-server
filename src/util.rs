//! Small helpers: time, files, running commands.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The longest `message` of an [`Outcome`]: casebmc shows at most this
/// much of a state's `detail`.
pub const MAX_MESSAGE_CHARS: usize = 128;
/// How much of a command's output is kept; the rest is read and dropped.
const MAX_OUTPUT: u64 = 1 << 20;

pub fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Local time as `YYYY-MM-DD hh:mm:ss`.
pub fn local_datetime(secs: u64) -> String {
    let t = secs as libc::time_t;
    // SAFETY: a zeroed tm is a valid out-parameter for localtime_r.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: t and tm are valid for the call.
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Local time without the seconds.
pub fn local_minute(secs: u64) -> String {
    let mut s = local_datetime(secs);
    s.truncate(16);
    s
}

/// 16 random hex digits (for temporary names).
pub fn random_hex() -> String {
    let mut b = [0u8; 8];
    // SAFETY: b is valid for its length.
    let n = unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
    if n != b.len() as isize {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        return format!("{:x}{:x}", std::process::id(), t);
    }
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// Writes `data` to `path` so that readers see either the old or the new
/// content, also across a power cut: a temporary file in the same
/// directory, fsync, rename, fsync of the directory. The file gets `mode`.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let mut attempt = 0;
    let (tmp, f) = loop {
        let tmp = dir.join(format!(".{}.tmp.{}", name.to_string_lossy(), random_hex()));
        match OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 5 => attempt += 1,
            Err(e) => return Err(e),
        }
    };
    let r = finish_write(f, &tmp, path, data, mode);
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

fn finish_write(mut f: File, tmp: &Path, path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    f.write_all(data)?;
    f.set_permissions(fs::Permissions::from_mode(mode))?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)?;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Creates `dir` (and its parents) and gives it `mode`.
pub fn make_dir(dir: &Path, mode: u32) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(mode))
}

/// What a command did: success, its last line of output (for logs and the
/// state's `detail`, at most `MAX_MESSAGE_CHARS`) and its standard output.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub message: String,
    pub stdout: String,
}

/// Waits for `child` until `timeout`: on its pidfd (no polling), or in
/// 50 ms steps where the kernel has none. `None` when the time ran out.
fn wait_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    // SAFETY: pidfd_open takes a pid and flags; a negative result is an error.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;
    // SAFETY: raw is a new file descriptor that nothing else owns.
    let pidfd = (raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(raw) });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s),
            Ok(None) => {}
            Err(_) => return None,
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        match &pidfd {
            Some(fd) => {
                use std::os::fd::AsRawFd;
                let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: p is valid for the call.
                unsafe { libc::poll(&mut p, 1, left.as_millis().min(i32::MAX as u128) as i32) };
            }
            None => std::thread::sleep(left.min(Duration::from_millis(50))),
        }
    }
}

/// Runs a command with its output captured. It runs in a process group of
/// its own, which is killed when the command ends or after `timeout`:
/// nothing it started stays behind, and nothing left holding its output
/// keeps the caller waiting.
pub fn run_captured(mut cmd: Command, timeout: Duration) -> Outcome {
    use std::os::unix::process::CommandExt;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome { ok: false, message: format!("cannot run: {}", e), stdout: String::new() },
    };
    let (tx, rx) = mpsc::channel();
    let readers: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>),
        child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>),
    ];
    for (i, r) in readers.into_iter().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = (&mut r).take(MAX_OUTPUT).read_to_end(&mut buf);
                let _ = io::copy(&mut r, &mut io::sink());
            }
            let _ = tx.send((i, buf));
        });
    }
    drop(tx);
    let status = wait_timeout(&mut child, timeout);
    // SAFETY: kill(2) on the process group the child leads.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    if status.is_none() {
        let _ = child.wait();
    }
    // A process that left the group (setsid) may still hold the pipes.
    let mut out = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok((i, buf)) => out[i] = buf,
            Err(_) => break,
        }
    }
    let stdout = String::from_utf8_lossy(&out[0]).into_owned();
    let text = format!("{}\n{}", stdout, String::from_utf8_lossy(&out[1]));
    let last: String = text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").chars().take(MAX_MESSAGE_CHARS).collect();
    let (ok, message) = match status {
        None => (false, "timed out".into()),
        Some(s) if s.success() => (true, last),
        Some(_) if !last.is_empty() => (false, last),
        Some(s) => (false, format!("exit status {}", s.code().map_or("?".into(), |c| c.to_string()))),
    };
    Outcome { ok, message, stdout }
}

/// Runs a command with its output going to ours (the terminal, or the
/// journal under systemd).
pub fn run_shown(mut cmd: Command, what: &str) -> Result<(), String> {
    match cmd.stdin(Stdio::null()).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("{} failed ({})", what, s)),
        Err(e) => Err(format!("cannot run {}: {}", what, e)),
    }
}

/// Runs a command without its input and error output; whether it succeeded.
pub fn run_quiet(mut cmd: Command) -> bool {
    cmd.stdin(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// The output of a command, trimmed, or empty when it fails to run.
pub fn output_of(mut cmd: Command) -> String {
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Whether standard input is a terminal.
pub fn stdin_is_tty() -> bool {
    // SAFETY: isatty has no preconditions.
    unsafe { libc::isatty(0) == 1 }
}

/// Whether `prog` is found in `PATH`.
pub fn have(prog: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(prog).is_file()))
}

/// The uid and gid of a user.
pub fn user_ids(user: &str) -> Option<(u32, u32)> {
    let name = std::ffi::CString::new(user).ok()?;
    // SAFETY: zeroed passwd is a valid out-parameter; buf outlives the call.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16384];
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call.
    let rc = unsafe { libc::getpwnam_r(name.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut res) };
    (rc == 0 && !res.is_null()).then_some((pw.pw_uid, pw.pw_gid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn captured_commands_and_timeouts() {
        assert_eq!(
            run_captured(sh("echo one; echo two >&2; exit 0"), Duration::from_secs(5)),
            Outcome { ok: true, message: "two".into(), stdout: "one\n".into() }
        );
        assert_eq!(run_captured(sh("exit 3"), Duration::from_secs(5)).message, "exit status 3");
        // The timeout kills the whole group, children included.
        let t = Instant::now();
        assert_eq!(run_captured(sh("sleep 30 & sleep 30"), Duration::from_millis(300)).message, "timed out");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(!run_captured(Command::new("/nonexistent/x"), Duration::from_secs(1)).ok);
        // Something left running in the background neither holds us up nor stays.
        let t = Instant::now();
        let o = run_captured(sh("sleep 30 & echo done"), Duration::from_secs(10));
        assert!(o.ok && o.message == "done" && t.elapsed() < Duration::from_secs(5), "{:?}", o);
        // Output past the limit is dropped, not left blocking the command.
        let o = run_captured(sh("head -c 3000000 /dev/zero | tr '\\0' x; echo; echo end"), Duration::from_secs(10));
        assert!(o.ok && o.stdout.len() == MAX_OUTPUT as usize, "{}", o.message);
        // One long line is cut for `detail`.
        let o = run_captured(sh("printf '%0500d\\n' 1"), Duration::from_secs(5));
        assert_eq!(o.message.chars().count(), MAX_MESSAGE_CHARS);
    }

    #[test]
    fn atomic_writes_set_the_mode() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a");
        atomic_write(&p, b"x", 0o755).unwrap();
        atomic_write(&p, b"yz", 0o644).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"yz");
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
        assert_eq!(random_hex().len(), 16);
        assert_eq!(user_ids("root"), Some((0, 0)));
        assert_eq!(user_ids("no-such-user-here"), None);
    }
}
