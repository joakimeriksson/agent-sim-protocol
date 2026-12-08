//! Transports: one byte-stream connection to a node, whichever way it was made (spawned on a
//! pipe; spawned and told to connect to `tcp:127.0.0.1:PORT`; awaited on a `listen:` address),
//! and the node's process. A `Link` moves frames: today a frame is one line (NDJSON); the
//! message codec on top of it is in `codec.rs`. Nothing here knows JSON.

use crate::fast::Ring;
use crate::kernel::KErr;
use crate::value::{py_str, str_repr, Obj, Value};
use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

pub enum FastIn<'a> {
    /// a message of this many bytes is on the node -> kernel ring
    Ring(usize),
    /// a JSON line came over the connection instead
    Line(&'a [u8]),
}

pub struct Link {
    pub name: String,
    r: File,
    w: File,
    buf: Vec<u8>,
    start: usize,
    end: usize,
    pub proc: Option<Child>,
    reply_timeout_s: Option<f64>,
}

// ----------------------------------------------------------------------------- reply timeout
//
// A node has `reply_timeout_s` to answer. Polling the fd before every read would cost a syscall
// per message; instead `recv` publishes its deadline in an atomic and blocks in read(2), and a
// watchdog thread, waking every 50 ms, interrupts the main thread with SIGUSR1 (handler
// installed without SA_RESTART) once the deadline has passed: read returns EINTR and `recv`
// reports the timeout. Nothing per message but two atomic stores.

static DEADLINE_NS: AtomicU64 = AtomicU64::new(0); // 0 = no read awaited
static WATCHDOG: Once = Once::new();
static MAIN_THREAD: AtomicUsize = AtomicUsize::new(0);

fn clock_base() -> Instant {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

fn now_ns() -> u64 {
    clock_base().elapsed().as_nanos() as u64 + 1
}

extern "C" fn on_sigusr1(_: libc::c_int) {}

fn start_watchdog() {
    WATCHDOG.call_once(|| {
        clock_base();
        MAIN_THREAD.store(unsafe { libc::pthread_self() } as usize, Ordering::SeqCst);
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_sigusr1 as *const () as usize;
            sa.sa_flags = 0; // no SA_RESTART: a blocked read returns EINTR
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
        }
        std::thread::Builder::new()
            .name("reply-watchdog".into())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_millis(50));
                let d = DEADLINE_NS.load(Ordering::SeqCst);
                if d != 0 && now_ns() >= d {
                    unsafe { libc::pthread_kill(MAIN_THREAD.load(Ordering::SeqCst) as libc::pthread_t, libc::SIGUSR1) };
                }
            })
            .expect("watchdog thread");
    });
}

pub fn exit_code(st: std::process::ExitStatus) -> i32 {
    st.code().unwrap_or_else(|| -st.signal().unwrap_or(0))
}

/// Waits up to `secs` for the process (None if it is still running then).
pub fn wait_timeout(proc: &mut Child, secs: f64) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
    let mut nap = Duration::from_micros(200);
    loop {
        match proc.try_wait() {
            Ok(Some(st)) => return Some(exit_code(st)),
            Ok(None) => {}
            Err(_) => return None,
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::sleep(nap.min(deadline - now));
        nap = (nap * 2).min(Duration::from_millis(20));
    }
}

/// poll(2) one fd for reading; Ok(true) when readable (or hung up) within `timeout_ms` (-1 = for ever).
fn poll_in(fd: RawFd, timeout_ms: i32) -> std::io::Result<bool> {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        let r = unsafe { libc::poll(&mut p, 1, timeout_ms) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        return Ok(r > 0);
    }
}

impl Link {
    fn new(name: &str, r: OwnedFd, w: OwnedFd, proc: Option<Child>, reply_timeout_s: Option<f64>) -> Link {
        let r = File::from(r);
        Link { name: name.to_string(), r, w: File::from(w), buf: vec![0; 1 << 16], start: 0, end: 0, proc, reply_timeout_s }
    }

    /// Writes one whole frame (one syscall in the usual case: the caller built it in a buffer).
    pub fn send(&mut self, frame: &[u8]) -> Result<(), KErr> {
        if let Err(e) = self.w.write_all(frame) {
            let why = io_why(&e);
            let note = self.exit_note();
            return Err(KErr::Node(format!("node {}: connection closed while writing ({}){}", self.name, why, note)));
        }
        Ok(())
    }

    /// Reads one frame: a line without its newline (or what is left at end of stream, as
    /// Python's readline gives it). `expect` names the awaited message for the errors.
    pub fn recv(&mut self, expect: &str) -> Result<&[u8], KErr> {
        let deadline = match self.reply_timeout_s {
            Some(s) => {
                start_watchdog();
                now_ns().saturating_add((s * 1e9) as u64)
            }
            None => 0,
        };
        let mut scanned = self.start;
        loop {
            if let Some(p) = self.buf[scanned..self.end].iter().position(|&c| c == b'\n') {
                let nl = scanned + p;
                let s = self.start;
                self.start = nl + 1;
                if self.start == self.end {
                    self.start = 0;
                    self.end = 0;
                }
                return Ok(&self.buf[s..nl + 1]);
            }
            scanned = self.end;
            if self.start > 0 && self.end == self.buf.len() {
                self.buf.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                scanned -= self.start;
                self.start = 0;
            }
            if self.end == self.buf.len() {
                let n = self.buf.len();
                self.buf.resize(n * 2, 0);
            }
            if deadline != 0 && now_ns() >= deadline {
                return Err(self.timed_out(expect));
            }
            DEADLINE_NS.store(deadline, Ordering::SeqCst);
            let r = self.r.read(&mut self.buf[self.end..]);
            DEADLINE_NS.store(0, Ordering::SeqCst);
            match r {
                Ok(0) => {
                    if self.end > self.start {
                        let s = self.start;
                        let e = self.end;
                        self.start = 0;
                        self.end = 0;
                        return Ok(&self.buf[s..e]);
                    }
                    let note = self.exit_note();
                    return Err(KErr::Node(format!("node {}: closed the connection while a {} was awaited{}", self.name, expect, note)));
                }
                Ok(n) => self.end += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    let note = self.exit_note();
                    return Err(KErr::Node(format!("node {}: closed the connection while a {} was awaited{}", self.name, expect, note)));
                }
            }
        }
    }

    fn timed_out(&mut self, expect: &str) -> KErr {
        let note = self.exit_note();
        KErr::Node(format!("node {}: no {} within {:.0} s of wall time{}", self.name, expect, self.reply_timeout_s.unwrap(), note))
    }

    /// Waits for a node's message on the fast path (FAST_PATH.md §3): the ring's head, spun on
    /// for `spin`, then `sleeping[0] = 1`, the head once more, and a block on the connection for
    /// a doorbell byte (0x00: look at the ring again) or a JSON line (a message too long for the
    /// ring). A doorbell that is no longer needed is skipped.
    pub fn recv_fast(&mut self, ring: &Ring, expect: &str, spin: Duration) -> Result<FastIn<'_>, KErr> {
        let deadline = match self.reply_timeout_s {
            Some(s) => {
                start_watchdog();
                now_ns().saturating_add((s * 1e9) as u64)
            }
            None => 0,
        };
        let head = ring.n2k_head();
        loop {
            while self.start < self.end && self.buf[self.start] == 0 {
                self.start += 1;
            }
            if self.start == self.end {
                self.start = 0;
                self.end = 0;
            }
            let h = head.load(Ordering::SeqCst);
            if h != 0 {
                return Ok(FastIn::Ring(h as usize));
            }
            if self.start < self.end {
                // a JSON line has begun on the connection
                return self.recv(expect).map(FastIn::Line);
            }
            let t0 = Instant::now();
            let mut h = 0;
            while t0.elapsed() < spin {
                h = head.load(Ordering::SeqCst);
                if h != 0 {
                    break;
                }
                std::hint::spin_loop();
            }
            if h != 0 {
                return Ok(FastIn::Ring(h as usize));
            }
            ring.sleeping(0).store(1, Ordering::SeqCst);
            let h = head.load(Ordering::SeqCst);
            if h != 0 {
                ring.sleeping(0).store(0, Ordering::SeqCst);
                return Ok(FastIn::Ring(h as usize));
            }
            if deadline != 0 && now_ns() >= deadline {
                ring.sleeping(0).store(0, Ordering::SeqCst);
                return Err(self.timed_out(expect));
            }
            if self.end == self.buf.len() {
                let n = self.buf.len();
                self.buf.resize(n * 2, 0);
            }
            DEADLINE_NS.store(deadline, Ordering::SeqCst);
            let r = self.r.read(&mut self.buf[self.end..]);
            DEADLINE_NS.store(0, Ordering::SeqCst);
            ring.sleeping(0).store(0, Ordering::SeqCst);
            match r {
                Ok(0) => {
                    let h = head.load(Ordering::SeqCst);
                    if h != 0 {
                        return Ok(FastIn::Ring(h as usize));
                    }
                    let note = self.exit_note();
                    return Err(KErr::Node(format!("node {}: closed the connection while a {} was awaited{}", self.name, expect, note)));
                }
                Ok(n) => self.end += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    let note = self.exit_note();
                    return Err(KErr::Node(format!("node {}: closed the connection while a {} was awaited{}", self.name, expect, note)));
                }
            }
        }
    }

    /// Publishes a message on the kernel -> node ring and rings the doorbell if the node sleeps.
    /// False (nothing sent) when the node has not consumed the previous message within `wait`.
    pub fn publish(&mut self, ring: &Ring, msg: &[u8], wait: Duration) -> Result<bool, KErr> {
        let head = ring.k2n_head();
        if head.load(Ordering::SeqCst) != 0 {
            let t0 = Instant::now();
            while head.load(Ordering::SeqCst) != 0 {
                if t0.elapsed() > wait {
                    return Ok(false);
                }
                std::thread::yield_now();
            }
        }
        ring.write_k2n(msg);
        head.store(msg.len() as u64, Ordering::SeqCst);
        if ring.sleeping(1).swap(0, Ordering::SeqCst) == 1 {
            self.send(&[0])?;
        }
        Ok(true)
    }

    /// "; it exited with N" if the node's process ends within 2 s (one that closed its end is
    /// usually on its way out), else "".
    pub fn exit_note(&mut self) -> String {
        match self.proc.as_mut().and_then(|p| wait_timeout(p, 2.0)) {
            Some(rc) => format!("; it exited with {rc}"),
            None => String::new(),
        }
    }

    /// Closes the connection and waits for the process (killing it after `wait_s`).
    pub fn close(mut self, wait_s: f64) -> Option<i32> {
        drop(std::mem::replace(&mut self.w, File::from(dev_null())));
        drop(std::mem::replace(&mut self.r, File::from(dev_null())));
        let mut proc = self.proc.take()?;
        if let Some(rc) = wait_timeout(&mut proc, wait_s) {
            return Some(rc);
        }
        let _ = proc.kill();
        proc.wait().ok().map(exit_code)
    }
}

fn dev_null() -> OwnedFd {
    File::open("/dev/null").expect("/dev/null").into()
}

fn io_why(e: &std::io::Error) -> String {
    // Python's form: [Errno 32] Broken pipe
    match e.raw_os_error() {
        Some(n) => {
            let s = e.to_string();
            let msg = s.split(" (os error").next().unwrap_or(&s).to_string();
            format!("[Errno {n}] {msg}")
        }
        None => e.to_string(),
    }
}

enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl Listener {
    fn fd(&self) -> RawFd {
        match self {
            Listener::Tcp(l) => l.as_raw_fd(),
            Listener::Unix(l) => l.as_raw_fd(),
        }
    }
}

/// A listening socket for a node that connects, and the address to tell the node.
fn listener(spec: Option<&Value>, run_dir: &str, name: &str) -> Result<(Listener, String), KErr> {
    let s = match spec {
        None => "tcp".to_string(),
        Some(Value::Str(s)) => s.lossy(),
        Some(v) => return Err(KErr::Config(format!("node {name}: listen must be tcp, tcp:HOST:PORT, unix or unix:PATH, not {}", crate::value::py_repr(v)))),
    };
    let bind_err = |e: std::io::Error, what: &str| KErr::Node(format!("node {name}: cannot listen on {what}: {e}"));
    if s == "tcp" || s.is_empty() {
        let l = TcpListener::bind("127.0.0.1:0").map_err(|e| bind_err(e, "tcp:127.0.0.1:0"))?;
        let port = l.local_addr().map_err(|e| bind_err(e, "tcp"))?.port();
        return Ok((Listener::Tcp(l), format!("tcp:127.0.0.1:{port}")));
    }
    if let Some(rest) = s.strip_prefix("tcp:") {
        let (host, port) = rest.rsplit_once(':').ok_or_else(|| KErr::Config(format!("node {name}: listen {}: expected tcp:HOST:PORT", str_repr(s.as_bytes()))))?;
        let port: u16 = port.trim().parse().map_err(|_| KErr::Config(format!("node {name}: listen {}: the port must be an integer", str_repr(s.as_bytes()))))?;
        let bind_host = if host.is_empty() { "0.0.0.0" } else { host };
        let l = TcpListener::bind((bind_host, port)).map_err(|e| bind_err(e, &s))?;
        let port = l.local_addr().map_err(|e| bind_err(e, &s))?.port();
        return Ok((Listener::Tcp(l), format!("tcp:{host}:{port}")));
    }
    if s == "unix" || s.starts_with("unix:") {
        let path = match s.strip_prefix("unix:") {
            Some(p) => p.to_string(),
            None => crate::util::py_path(&format!("{run_dir}/{name}.sock")),
        };
        if Path::new(&path).exists() || std::fs::symlink_metadata(&path).is_ok() {
            let _ = std::fs::remove_file(&path);
        }
        let l = UnixListener::bind(&path).map_err(|e| bind_err(e, &path))?;
        return Ok((Listener::Unix(l), format!("unix:{path}")));
    }
    Err(KErr::Config(format!("node {name}: listen must be tcp, tcp:HOST:PORT, unix or unix:PATH, not {}", str_repr(s.as_bytes()))))
}

/// Opens the link to one node as its topology entry says.
pub fn open_link(name: &str, spec: &Obj, run_dir: &str, connect_timeout_s: f64, reply_timeout_s: Option<f64>) -> Result<Link, KErr> {
    let cmd = spec.get_nn("cmd");
    let listen = spec.get_nn("listen");
    let cwd = spec.get_nn("cwd").map(py_str);
    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(e) = spec.get("env") {
        if e.truthy() {
            match e {
                Value::Obj(o) => {
                    for (k, v) in &o.0 {
                        env.push((k.lossy(), py_str(v)));
                    }
                }
                _ => return Err(KErr::Config(format!("node {name}: env must be a mapping"))),
            }
        }
    }
    let argv: Option<Vec<String>> = match cmd {
        None => None,
        Some(Value::Arr(a)) => Some(a.iter().map(py_str).collect()),
        Some(_) => return Err(KErr::Config(format!("node {name}: cmd must be a list of strings"))),
    };
    let connects = listen.is_some() || argv.as_ref().is_some_and(|a| a.iter().any(|s| s.contains("$LOCKSTEP")));
    let command = |argv: &[String]| -> Result<Command, KErr> {
        if argv.is_empty() {
            return Err(KErr::Node(format!("node {name}: cmd is empty")));
        }
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        if let Some(d) = &cwd {
            c.current_dir(d);
        }
        for (k, v) in &env {
            c.env(k, v);
        }
        Ok(c)
    };
    let spawn_err = |argv: &[String], e: std::io::Error| KErr::Node(format!("node {name}: cannot start {}: {}", str_repr(argv[0].as_bytes()), io_why(&e)));
    if !connects {
        let Some(argv) = argv else {
            return Err(KErr::Config(format!("node {name}: needs cmd (spawned on a pipe) or listen (it connects)")));
        };
        let mut c = command(&argv)?;
        c.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = c.spawn().map_err(|e| spawn_err(&argv, e))?;
        let w: OwnedFd = child.stdin.take().unwrap().into();
        let r: OwnedFd = child.stdout.take().unwrap().into();
        return Ok(Link::new(name, r, w, Some(child), reply_timeout_s));
    }
    let (srv, addr) = listener(listen, run_dir, name)?;
    let mut proc = None;
    if let Some(argv) = &argv {
        let argv: Vec<String> = argv.iter().map(|a| a.replace("$LOCKSTEP", &addr)).collect();
        let mut c = command(&argv)?;
        c.stdin(Stdio::null());
        proc = Some(c.spawn().map_err(|e| spawn_err(&argv, e))?);
    } else {
        eprintln!("[kernel] node {name}: waiting for it to connect to {addr}");
    }
    let ms = (connect_timeout_s * 1000.0).clamp(0.0, i32::MAX as f64) as i32;
    let ready = poll_in(srv.fd(), ms).unwrap_or(false);
    if !ready {
        let mut note = String::new();
        if let Some(p) = proc.as_mut() {
            match p.try_wait() {
                Ok(Some(st)) => note = format!("; it exited with {}", exit_code(st)),
                _ => {
                    let _ = p.kill();
                    let _ = p.wait();
                }
            }
        }
        return Err(KErr::Node(format!("node {name}: did not connect to {addr} within {connect_timeout_s:.0} s{note}")));
    }
    let fd: OwnedFd = match &srv {
        Listener::Tcp(l) => {
            let (s, _) = l.accept().map_err(|e| KErr::Node(format!("node {name}: accept on {addr}: {e}")))?;
            let _ = s.set_nodelay(true);
            s.into()
        }
        Listener::Unix(l) => {
            let (s, _) = l.accept().map_err(|e| KErr::Node(format!("node {name}: accept on {addr}: {e}")))?;
            s.into()
        }
    };
    drop(srv);
    let raw = fd.into_raw_fd();
    // blocking, whatever the listener was
    unsafe {
        let fl = libc::fcntl(raw, libc::F_GETFL);
        libc::fcntl(raw, libc::F_SETFL, fl & !libc::O_NONBLOCK);
    }
    let dup = unsafe { libc::dup(raw) };
    if dup < 0 {
        return Err(KErr::Node(format!("node {name}: dup: {}", std::io::Error::last_os_error())));
    }
    unsafe {
        libc::fcntl(dup, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    let r = unsafe { OwnedFd::from_raw_fd(raw) };
    let w = unsafe { OwnedFd::from_raw_fd(dup) };
    Ok(Link::new(name, r, w, proc, reply_timeout_s))
}
