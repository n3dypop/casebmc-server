//! The dashboard (`casebmc-server web`): the stacks and casebmc in a browser.
//!
//! `casebmc-server-web.service` runs it as the user casebmc-server-web (not
//! root) on 127.0.0.1:8470; a reverse proxy (the proxy stack, say) puts it
//! on the tailnet.
//!
//! - `GET /`, `/app.js`: the page.
//! - `GET /api/v1/stacks`: the stacks, read here (as `list` does).
//! - `GET /api/v1/status`, `/api/v1/history`: casebmc's, over its socket.
//! - `GET /api/v1/summary`: the stacks and casebmc's status together, for
//!   other dashboards (Glance, Homepage).
//! - `GET /api/v1/auth`: whether the token is right.
//! - `GET /api/v1/stacks/<name>/logs?lines=200&monitor=1` and
//!   `POST /api/v1/stacks/<name>/<start|stop|restart|reload|run>`: done by
//!   the helper ([`helper`], root), which systemd starts for each request
//!   on its socket.
//! - `POST /api/v1/casebmc`: a casebmc request, as `casebmc` sends it.
//!
//! Reading is open to whoever reaches the page. The rest needs the
//! dashboard's token (`sudo casebmc-server web-token`, readable by root and
//! casebmc-server-web only) as `Authorization: Bearer`: a header, not a
//! cookie, so no other site can send it (no CSRF). It is not casebmc's API
//! token: the casebmc group may read that one, and it must not reach the
//! stacks, which only root controls.

use crate::paths::Paths;
use crate::stack::is_stack_name;
use crate::util::{atomic_write, make_dir, run_captured, user_ids};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response, Server};

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8470";
const CASEBMC_SOCKET: &str = "/run/casebmc/casebmc.sock";
const HELPER_SOCKET: &str = "/run/casebmc-server/web-helper.sock";
/// The dashboard runs as this user; the token is readable by its group.
const WEB_USER: &str = "casebmc-server-web";
/// The token's file, in `/etc/casebmc-server`.
const TOKEN_FILE: &str = "web-token";
/// A shorter token is not taken.
const MIN_TOKEN: usize = 16;
/// Requests handled at once; more are turned away with 503.
const MAX_CLIENTS: usize = 16;
/// A request's body (a casebmc request).
const MAX_BODY: u64 = 64 * 1024;
/// An answer from casebmc or the helper.
const MAX_ANSWER: u64 = 16 << 20;
/// Lines of logs asked for at most.
const MAX_LINES: u64 = 2000;
/// What the helper does to a stack.
const OPS: [&str; 5] = ["start", "stop", "restart", "reload", "run"];
/// How long casebmc may take to answer.
const CASEBMC_TIMEOUT: Duration = Duration::from_secs(10);
/// How long logs may take.
const LOGS_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the helper waits for a start or a run (a compose stack pulls
/// its images; its unit ends it at 15 minutes). The job goes on after it.
const OP_TIMEOUT: Duration = Duration::from_secs(14 * 60);

const PAGE: &str = include_str!("www/index.html");
const SCRIPT: &str = include_str!("www/app.js");

#[derive(Debug, PartialEq)]
enum Route {
    Page,
    Script,
    Stacks,
    Status,
    History { seconds: Option<u64>, points: Option<u64> },
    Summary,
    Auth,
    Logs { name: String, monitor: bool, lines: u64 },
    Op { name: String, op: &'static str },
    Casebmc,
    BadMethod,
    NotFound,
}

fn query<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    url.split_once('?')?.1.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == key).then_some(v)
    })
}

fn num(url: &str, key: &str) -> Option<u64> {
    query(url, key)?.parse().ok()
}

fn route(m: &Method, url: &str) -> Route {
    let path = url.split('?').next().unwrap_or("");
    let get = *m == Method::Get;
    let post = *m == Method::Post;
    let only = |ok: bool, r: Route| if ok { r } else { Route::BadMethod };
    match path {
        "/" => return only(get, Route::Page),
        "/app.js" => return only(get, Route::Script),
        "/api/v1/stacks" => return only(get, Route::Stacks),
        "/api/v1/status" => return only(get, Route::Status),
        "/api/v1/history" => return only(get, Route::History { seconds: num(url, "seconds"), points: num(url, "points") }),
        "/api/v1/summary" => return only(get, Route::Summary),
        "/api/v1/auth" => return only(get, Route::Auth),
        "/api/v1/casebmc" => return only(post, Route::Casebmc),
        _ => {}
    }
    let Some(rest) = path.strip_prefix("/api/v1/stacks/") else { return Route::NotFound };
    let Some((name, what)) = rest.split_once('/') else { return Route::NotFound };
    if !is_stack_name(name) {
        return Route::NotFound;
    }
    if what == "logs" {
        let monitor = matches!(query(url, "monitor"), Some("1" | "true"));
        let lines = num(url, "lines").unwrap_or(200).clamp(1, MAX_LINES);
        return only(get, Route::Logs { name: name.into(), monitor, lines });
    }
    match OPS.iter().find(|o| **o == what) {
        Some(op) => only(post, Route::Op { name: name.into(), op }),
        None => Route::NotFound,
    }
}

/// Compares in a time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The token in `path`, if it is long enough and others cannot read it.
fn read_token(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    if m.mode() & 0o007 != 0 {
        return None;
    }
    let t = std::fs::read_to_string(path).ok()?.trim().to_string();
    (t.len() >= MIN_TOKEN).then_some(t)
}

/// `web-token`: a new token for the dashboard (the old one stops working),
/// printed once.
pub fn new_token(paths: &Paths) -> Result<(), String> {
    let (_, gid) = user_ids(WEB_USER).ok_or_else(|| format!("no user {} (is the package installed?)", WEB_USER))?;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).map_err(|e| format!("/dev/urandom: {}", e))?;
    let t: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    let path = paths.etc.join(TOKEN_FILE);
    // Written for root alone, then given to the dashboard's group.
    make_dir(&paths.etc, 0o755)
        .and_then(|_| atomic_write(&path, format!("{}\n", t).as_bytes(), 0o640))
        .and_then(|_| std::os::unix::fs::chown(&path, None, Some(gid)))
        .map_err(|e| format!("{}: {}", path.display(), e))?;
    println!("{}", t);
    println!("the dashboard's token ({}, 0640 root:{}); the old one no longer works", path.display(), WEB_USER);
    Ok(())
}

/// One JSON request, one JSON answer, over a Unix socket.
fn ask(socket: &Path, req: &Value, timeout: Duration) -> Result<Value, String> {
    let s = UnixStream::connect(socket).map_err(|e| format!("{}: {}", socket.display(), e))?;
    s.set_read_timeout(Some(timeout)).and_then(|_| s.set_write_timeout(Some(CASEBMC_TIMEOUT))).map_err(|e| e.to_string())?;
    let mut line = req.to_string();
    line.push('\n');
    (&s).write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let mut answer = String::new();
    BufReader::new(s.take(MAX_ANSWER)).read_line(&mut answer).map_err(|e| e.to_string())?;
    serde_json::from_str(&answer).map_err(|e| format!("bad answer: {}", e))
}

fn ok(data: Value) -> Value {
    json!({ "ok": true, "data": data })
}

fn err(e: impl std::fmt::Display) -> Value {
    json!({ "ok": false, "error": e.to_string() })
}

pub struct Web {
    pub paths: Paths,
    pub casebmc: PathBuf,
    pub helper: PathBuf,
}

impl Web {
    fn casebmc(&self, req: &Value) -> Result<Value, String> {
        ask(&self.casebmc, req, CASEBMC_TIMEOUT).map_err(|e| format!("casebmc: {}", e))
    }

    fn helper(&self, req: &Value, timeout: Duration) -> Result<Value, String> {
        ask(&self.helper, req, timeout).map_err(|e| format!("the helper: {}", e))
    }

    /// Why the request may not go on, if it may not. The token is read
    /// each time (`web-token` may have made a new one).
    fn refused(&self, req: &Request) -> Option<&'static str> {
        let Some(t) = read_token(&self.paths.etc.join(TOKEN_FILE)) else {
            return Some("no token yet: make one with `sudo casebmc-server web-token`");
        };
        let given = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
            .and_then(|h| h.value.as_str().strip_prefix("Bearer "))
            .unwrap_or("")
            .trim();
        if given.is_empty() {
            return Some("this needs the dashboard's token");
        }
        (!same(given.as_bytes(), t.as_bytes())).then_some("wrong token")
    }

    fn status(&self) -> Result<Value, String> {
        self.casebmc(&json!({ "cmd": "status" }))
    }

    fn handle(&self, mut req: Request) {
        let r = route(req.method(), req.url());
        let gated = matches!(r, Route::Auth | Route::Logs { .. } | Route::Op { .. } | Route::Casebmc);
        if gated {
            if let Some(why) = self.refused(&req) {
                return json(req, 401, &err(why));
            }
        }
        let (code, body) = match r {
            Route::Page => return page(req, "text/html; charset=utf-8", PAGE),
            Route::Script => return page(req, "text/javascript; charset=utf-8", SCRIPT),
            Route::Stacks => (200, ok(crate::commands::list_json(&self.paths))),
            Route::Status => answered(self.status()),
            Route::History { seconds, points } => {
                answered(self.casebmc(&json!({ "cmd": "history", "seconds": seconds, "points": points })))
            }
            Route::Summary => {
                let stacks = crate::commands::list_json(&self.paths);
                let list = stacks.as_array().map(Vec::as_slice).unwrap_or_default();
                let up = list.iter().filter(|s| s["monitor"]["state"] == "up").count();
                let casebmc = self.status().ok().filter(|a| a["ok"] == true).map(|a| a["data"].clone());
                (
                    200,
                    ok(
                        json!({ "version": env!("CARGO_PKG_VERSION"), "up": up, "total": list.len(), "stacks": stacks, "casebmc": casebmc }),
                    ),
                )
            }
            Route::Auth => (200, ok(json!(true))),
            Route::Logs { name, monitor, lines } => {
                answered(self.helper(&json!({ "op": "logs", "name": name, "monitor": monitor, "lines": lines }), LOGS_TIMEOUT))
            }
            Route::Op { name, op } => answered(self.helper(&json!({ "op": op, "name": name }), OP_TIMEOUT)),
            Route::Casebmc => {
                let mut body = String::new();
                let read = req.as_reader().take(MAX_BODY + 1).read_to_string(&mut body);
                match (read, serde_json::from_str::<Value>(&body)) {
                    (Ok(n), _) if n as u64 > MAX_BODY => (413, err("request too large")),
                    (Ok(_), Ok(v)) if v["cmd"].is_string() => answered(self.casebmc(&v)),
                    (Ok(_), Ok(_)) => (400, err("a casebmc request is an object with `cmd`")),
                    (Ok(_), Err(e)) => (400, err(format!("bad request: {}", e))),
                    (Err(e), _) => (400, err(e)),
                }
            }
            Route::BadMethod => (405, err("method not allowed")),
            Route::NotFound => (404, err("not found")),
        };
        json(req, code, &body)
    }
}

/// casebmc's or the helper's answer as it is; 502 when there was none.
fn answered(a: Result<Value, String>) -> (u16, Value) {
    match a {
        Ok(v) => (200, v),
        Err(e) => (502, err(e)),
    }
}

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("a valid header")
}

fn send(req: Request, code: u16, ctype: &str, body: Vec<u8>, extra: Option<Header>) {
    let mut r = Response::from_data(body)
        .with_status_code(code)
        .with_header(header("Content-Type", ctype))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Content-Type-Options", "nosniff"))
        .with_header(header("Referrer-Policy", "no-referrer"));
    if let Some(h) = extra {
        r = r.with_header(h);
    }
    let _ = req.respond(r);
}

fn json(req: Request, code: u16, v: &Value) {
    send(req, code, "application/json", v.to_string().into_bytes(), None);
}

fn page(req: Request, ctype: &str, body: &str) {
    // Nothing from other places; not inside another site's frame.
    let csp = header("Content-Security-Policy", "default-src 'self'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'");
    send(req, 200, ctype, body.as_bytes().to_vec(), Some(csp));
}

/// Gives the slot back when the request is done, a panic included.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve(server: Server, web: Arc<Web>) {
    let busy = Arc::new(AtomicUsize::new(0));
    for req in server.incoming_requests() {
        if busy.fetch_add(1, Ordering::SeqCst) >= MAX_CLIENTS {
            busy.fetch_sub(1, Ordering::SeqCst);
            json(req, 503, &err("busy"));
            continue;
        }
        let slot = Slot(busy.clone());
        let web = web.clone();
        let _ = std::thread::Builder::new().name("web".into()).spawn(move || {
            let _slot = slot;
            web.handle(req);
        });
    }
}

/// `casebmc-server web`.
pub fn run(listen: &str) -> Result<(), String> {
    let addr: std::net::SocketAddr =
        listen.parse().map_err(|_| format!("`{}` is not an address and port (127.0.0.1:8470, say)", listen))?;
    let server = Server::http(addr).map_err(|e| format!("cannot listen on {}: {}", listen, e))?;
    println!("dashboard on http://{}", listen);
    if !addr.ip().is_loopback() {
        println!("warning: listening beyond this machine; a reverse proxy on the tailnet is the safer way");
    }
    let web = Web { paths: Paths::default(), casebmc: CASEBMC_SOCKET.into(), helper: HELPER_SOCKET.into() };
    serve(server, Arc::new(web));
    Ok(())
}

/// `_web-helper`: one request on standard input (the socket systemd
/// accepted), its answer on standard output. Runs as root.
pub fn helper(paths: &Paths) -> Result<(), String> {
    let mut line = String::new();
    std::io::stdin().lock().take(4096).read_line(&mut line).map_err(|e| e.to_string())?;
    let answer = match serde_json::from_str::<Value>(&line) {
        Ok(v) => helper_answer(paths, &v),
        Err(e) => err(format!("bad request: {}", e)),
    };
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", answer).and_then(|_| out.flush()).map_err(|e| e.to_string())
}

fn helper_answer(paths: &Paths, v: &Value) -> Value {
    let name = v["name"].as_str().unwrap_or("");
    if !is_stack_name(name) {
        return err("no such stack");
    }
    let op = v["op"].as_str().unwrap_or("");
    let (cmd, timeout) = if op == "logs" {
        let lines = v["lines"].as_u64().unwrap_or(200).clamp(1, MAX_LINES) as u32;
        match crate::commands::logs_tail(paths, name, v["monitor"] == true, lines) {
            Ok(c) => (c, LOGS_TIMEOUT),
            Err(e) => return err(e),
        }
    } else if OPS.contains(&op) {
        let exe = std::env::current_exe().unwrap_or_else(|_| crate::paths::PROGRAM.into());
        let mut c = std::process::Command::new(exe);
        c.arg(op).arg(name);
        (c, OP_TIMEOUT)
    } else {
        return err(format!("unknown operation `{}`", op));
    };
    let o = run_captured(cmd, timeout);
    let text = format!("{}{}", o.stdout, o.stderr);
    if o.ok {
        ok(json!(text))
    } else if o.message == "timed out" && op != "logs" {
        // systemd's job goes on without us.
        json!({ "ok": false, "error": format!("{} of {} still going after {} minutes; see its logs", op, name, OP_TIMEOUT.as_secs() / 60), "data": text })
    } else {
        json!({ "ok": false, "error": o.message, "data": text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpStream;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    #[test]
    fn routes() {
        let g = Method::Get;
        let p = Method::Post;
        assert_eq!(route(&g, "/"), Route::Page);
        assert_eq!(route(&p, "/"), Route::BadMethod);
        assert_eq!(route(&g, "/api/v1/history?seconds=60&points=10"), Route::History { seconds: Some(60), points: Some(10) });
        assert_eq!(route(&g, "/api/v1/stacks/dns/logs"), Route::Logs { name: "dns".into(), monitor: false, lines: 200 });
        assert_eq!(
            route(&g, "/api/v1/stacks/dns/logs?monitor=1&lines=99999"),
            Route::Logs { name: "dns".into(), monitor: true, lines: 2000 }
        );
        assert_eq!(route(&p, "/api/v1/stacks/dns/restart"), Route::Op { name: "dns".into(), op: "restart" });
        assert_eq!(route(&g, "/api/v1/stacks/dns/restart"), Route::BadMethod);
        assert_eq!(route(&p, "/api/v1/stacks/dns/remove"), Route::NotFound);
        assert_eq!(route(&p, "/api/v1/stacks/../restart"), Route::NotFound);
        assert_eq!(route(&p, "/api/v1/stacks/a/b/restart"), Route::NotFound);
        assert_eq!(route(&g, "/api/v1/casebmc"), Route::BadMethod);
        assert_eq!(route(&g, "/etc/passwd"), Route::NotFound);
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
    }

    #[test]
    fn tokens_others_can_read_are_not_used() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        std::fs::write(&f, "secret-token-0123456789\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(read_token(&f).as_deref(), Some("secret-token-0123456789"));
        for mode in [0o644, 0o641, 0o642] {
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(read_token(&f), None, "{:o}", mode);
        }
        std::fs::write(&f, "short\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(read_token(&f), None, "too short");
        assert_eq!(read_token(&d.path().join("none")), None);
    }

    #[test]
    fn the_helper_checks_what_it_is_asked() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        assert_eq!(helper_answer(&paths, &json!({ "op": "start", "name": "../x" }))["error"], "no such stack");
        assert_eq!(helper_answer(&paths, &json!({ "op": "remove", "name": "web" }))["error"], "unknown operation `remove`");
        assert!(helper_answer(&paths, &json!({ "op": "logs", "name": "web" }))["error"].as_str().unwrap().contains("no stack `web`"));
    }

    /// Answers each line with `answer(request)`, like casebmc and the helper.
    fn fake(path: &Path, answer: fn(&Value) -> Value) {
        let l = UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                let a = answer(&serde_json::from_str(&line).unwrap());
                let _ = writeln!(&s, "{}", a);
            }
        });
    }

    fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, Value) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let auth = token.map(|t| format!("Authorization: Bearer {}\r\n", t)).unwrap_or_default();
        write!(s, "{} {} HTTP/1.1\r\nHost: x\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}", method, path, auth, body.len(), body)
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        let code = out[9..12].parse().unwrap();
        let body = out.split_once("\r\n\r\n").unwrap().1;
        (code, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    #[test]
    fn serves_the_page_and_the_api() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        std::fs::create_dir_all(&paths.etc).unwrap();
        let token = paths.etc.join(TOKEN_FILE);
        std::fs::write(&token, "tok-0123456789abcdef\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o640)).unwrap();
        let casebmc = d.path().join("casebmc.sock");
        let helper = d.path().join("helper.sock");
        fake(&casebmc, |r| match r["cmd"].as_str() {
            Some("status") => json!({ "ok": true, "data": { "hostname": "pi" } }),
            Some(c) => json!({ "ok": true, "data": c }),
            None => json!({ "ok": false }),
        });
        fake(&helper, |r| json!({ "ok": true, "data": format!("{} {}", r["op"].as_str().unwrap(), r["name"].as_str().unwrap()) }));
        std::fs::create_dir_all(paths.stack("dns")).unwrap();
        std::fs::write(
            paths.stack("dns").join("stack.toml"),
            "kind = \"compose\"\ndescription = \"DNS\"\nlinks = { admin = \"http://dns.{host}/\" }\n",
        )
        .unwrap();
        std::fs::write(paths.stack("dns").join("compose.yaml"), "services: {}\n").unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        std::thread::spawn(move || serve(server, Arc::new(Web { paths, casebmc, helper })));

        let (code, v) = http(port, "GET", "/api/v1/stacks", None, "");
        assert_eq!((code, &v["data"][0]["name"], &v["data"][0]["description"]), (200, &json!("dns"), &json!("DNS")), "{}", v);
        let url = v["data"][0]["links"][0]["url"].as_str().unwrap();
        assert!(
            v["data"][0]["links"][0]["name"] == "admin"
                && url.starts_with("http://dns.")
                && !url.starts_with("http://dns./")
                && !url.contains("{host}"),
            "{}",
            v
        );
        assert_eq!(http(port, "GET", "/api/v1/status", None, "").1["data"]["hostname"], "pi");
        let (_, v) = http(port, "GET", "/api/v1/summary", None, "");
        assert_eq!((&v["data"]["total"], &v["data"]["casebmc"]["hostname"]), (&json!(1), &json!("pi")));
        assert_eq!(http(port, "POST", "/api/v1/stacks/dns/restart", None, "").0, 401);
        assert_eq!(http(port, "POST", "/api/v1/stacks/dns/restart", Some("tok-0123456789abcde"), "").0, 401);
        assert_eq!(http(port, "GET", "/api/v1/auth", Some("tok-0123456789abcdef"), "").0, 200);
        assert_eq!(http(port, "POST", "/api/v1/stacks/dns/restart", Some("tok-0123456789abcdef"), "").1["data"], "restart dns");
        assert_eq!(http(port, "GET", "/api/v1/stacks/dns/logs", Some("tok-0123456789abcdef"), "").1["data"], "logs dns");
        assert_eq!(
            http(port, "POST", "/api/v1/casebmc", Some("tok-0123456789abcdef"), "{\"cmd\":\"history_clear\"}").1["data"],
            "history_clear"
        );
        assert_eq!(http(port, "POST", "/api/v1/casebmc", Some("tok-0123456789abcdef"), "[1]").0, 400);
        assert_eq!(http(port, "POST", "/api/v1/casebmc", None, "{\"cmd\":\"history_clear\"}").0, 401);
        assert_eq!(http(port, "DELETE", "/api/v1/stacks", None, "").0, 405);
        assert_eq!(http(port, "GET", "/nope", None, "").0, 404);
    }
}
