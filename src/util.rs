//! Small helpers: time, files, running commands.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
/// state's `detail`) and its standard output.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub message: String,
    pub stdout: String,
}

/// Runs a command with its output captured, killing it (and everything it
/// started) after `timeout`.
pub fn run_captured(mut cmd: Command, timeout: Duration) -> Outcome {
    use std::os::unix::process::CommandExt;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome { ok: false, message: format!("cannot run: {}", e), stdout: String::new() },
    };
    let read = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(r) = r {
                let _ = r.take(1 << 20).read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = read(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = read(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) | Err(_) => {
                // SAFETY: kill(2) on the process group the child leads.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    let text = format!("{}\n{}", stdout, String::from_utf8_lossy(&err.join().unwrap_or_default()));
    let last = text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_string();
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

    #[test]
    fn captured_commands_and_timeouts() {
        let mut c = Command::new("sh");
        c.args(["-c", "echo one; echo two >&2; exit 0"]);
        assert_eq!(run_captured(c, Duration::from_secs(5)), Outcome { ok: true, message: "two".into(), stdout: "one\n".into() });
        let mut c = Command::new("sh");
        c.args(["-c", "exit 3"]);
        assert_eq!(run_captured(c, Duration::from_secs(5)).message, "exit status 3");
        // The timeout kills the whole group, children included.
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 30 & sleep 30"]);
        let t = Instant::now();
        assert_eq!(run_captured(c, Duration::from_millis(300)).message, "timed out");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(!run_captured(Command::new("/nonexistent/x"), Duration::from_secs(1)).ok);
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
