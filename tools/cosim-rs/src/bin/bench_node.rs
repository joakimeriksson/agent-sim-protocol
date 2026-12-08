//! A minimal lock-step node for measuring and testing the kernel. It asks to be woken every
//! `--period-us`, publishes one signal (`--out NAME`, a 3-float vector) every step and takes one
//! in (`--in NAME`). With `--fast` it takes the fast path when the kernel offers it
//! (tools/cosim/FAST_PATH.md: layout-1 records on a shared-memory ring, spin then block on the
//! connection for a doorbell). `--frames` adds ports eth0 (eth) and can0 (can) and sends one
//! frame on each every third step; `--log-inputs` logs every step's inputs as JSON, so a run
//! shows that the node saw the same inputs on either path.
//!
//!     cosim-bench-node [--lockstep tcp:HOST:PORT | unix:PATH] [--period-us N] [--out A] [--in B]
//!                      [--fast] [--frames] [--log-inputs] [--spin-us N]

use cosim_kernel::fast::{self, KernelMsg};
use cosim_kernel::json;
use cosim_kernel::value::{Str, Value};
use memmap2::MmapMut;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct Conn {
    r: Box<dyn Read>,
    w: Box<dyn Write>,
    buf: Vec<u8>,
    start: usize,
    end: usize,
}

impl Conn {
    /// Fills the buffer with what the connection has (blocking); false at end of stream.
    fn fill(&mut self) -> bool {
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        }
        if self.end == self.buf.len() {
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
            if self.end == self.buf.len() {
                let n = self.buf.len();
                self.buf.resize(2 * n, 0);
            }
        }
        loop {
            match self.r.read(&mut self.buf[self.end..]) {
                Ok(0) => return false,
                Ok(n) => {
                    self.end += n;
                    return true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
    }

    fn line(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(p) = self.buf[self.start..self.end].iter().position(|&c| c == b'\n') {
                let l = self.buf[self.start..self.start + p].to_vec();
                self.start += p + 1;
                return Some(l);
            }
            if !self.fill() {
                return None;
            }
        }
    }

    fn send(&mut self, b: &[u8]) {
        self.w.write_all(b).unwrap();
        self.w.flush().unwrap();
    }
}

struct Ring {
    map: MmapMut,
    ring_bytes: usize,
}

impl Ring {
    fn open(path: &str) -> Ring {
        let f = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let map = unsafe { MmapMut::map_mut(&f).unwrap() };
        assert_eq!(&map[0..8], fast::MAGIC);
        let ring_bytes = u32::from_le_bytes(map[12..16].try_into().unwrap()) as usize;
        Ring { map, ring_bytes }
    }
    fn a64(&self, off: usize) -> &AtomicU64 {
        unsafe { &*(self.map.as_ptr().add(off) as *const AtomicU64) }
    }
    fn sleeping(&self, who: usize) -> &AtomicU32 {
        unsafe { &*(self.map.as_ptr().add(192 + 4 * who) as *const AtomicU32) }
    }
}

enum Msg {
    Json(Value),
    Kernel(KernelMsg),
}

struct Node {
    conn: Conn,
    ring: Option<Ring>,
    spin: Duration,
    ports: Vec<Str>,
    signals_in: Vec<Str>,
    out: Vec<u8>,
}

impl Node {
    /// The kernel's next message: a JSON line, or (fast) a record on the ring.
    fn recv(&mut self) -> Option<Msg> {
        let Some(ring) = &self.ring else {
            let l = self.conn.line()?;
            return Some(Msg::Json(json::parse(&l).expect("kernel JSON")));
        };
        let head = ring.a64(64);
        loop {
            let c = &mut self.conn;
            while c.start < c.end && c.buf[c.start] == 0 {
                c.start += 1;
            }
            let mut h = head.load(Ordering::SeqCst);
            if h == 0 && c.start < c.end {
                let l = self.conn.line()?;
                return Some(Msg::Json(json::parse(&l).expect("kernel JSON")));
            }
            let t0 = Instant::now();
            while h == 0 && t0.elapsed() < self.spin {
                std::hint::spin_loop();
                h = head.load(Ordering::SeqCst);
            }
            if h == 0 {
                ring.sleeping(1).store(1, Ordering::SeqCst);
                h = head.load(Ordering::SeqCst);
                if h == 0 {
                    let alive = self.conn.fill();
                    ring.sleeping(1).store(0, Ordering::SeqCst);
                    if !alive {
                        h = head.load(Ordering::SeqCst);
                        if h == 0 {
                            return None;
                        }
                    } else {
                        continue;
                    }
                } else {
                    ring.sleeping(1).store(0, Ordering::SeqCst);
                }
            }
            let msg = unsafe { std::slice::from_raw_parts(ring.map.as_ptr().add(fast::HEADER), h as usize) }.to_vec();
            head.store(0, Ordering::SeqCst);
            return Some(Msg::Kernel(fast::decode_from_kernel(&msg, &self.ports, &self.signals_in).expect("kernel record")));
        }
    }

    /// Sends a done: a JSON line, or (fast) a record on the ring with a doorbell if the kernel sleeps.
    fn send_done(&mut self, t: u64, wake: u64, outs: &[Value]) {
        let Some(ring) = &self.ring else {
            let mut d = Vec::new();
            d.extend_from_slice(format!("{{\"type\":\"done\",\"t\":{t},\"wake\":{wake},\"out\":[").as_bytes());
            for (i, o) in outs.iter().enumerate() {
                if i > 0 {
                    d.push(b',');
                }
                json::write(o, &mut d);
            }
            d.extend_from_slice(b"]}\n");
            self.conn.send(&d);
            return;
        };
        let b = &mut self.out;
        b.clear();
        rec(b, fast::K_DONE, outs.len() as u16, |b| {
            b.extend_from_slice(&t.to_le_bytes());
            b.extend_from_slice(&wake.to_le_bytes());
        });
        for o in outs {
            let ob = o.as_obj().unwrap();
            let canonical_frame = ob.get("type").unwrap().is_str("frame");
            if canonical_frame {
                // this node's frames are built in the canonical order of FAST_PATH.md §2
                let port = self.ports.iter().position(|p| Some(p.as_bytes()) == ob.get("port").and_then(|v| v.as_str_bytes_opt())).unwrap() as u16;
                let can = ob.get("kind").unwrap().is_str("can");
                let data = unhex(ob.get("data").unwrap().as_str_bytes_opt().unwrap());
                let id = match ob.get("can_id") {
                    Some(Value::Int(i)) => *i as u32,
                    _ => 0,
                };
                let flags = if ob.contains("ext") { 1u8 } else { 0 };
                let tt = match ob.get("t") {
                    Some(Value::Int(i)) => *i as u64,
                    _ => t,
                };
                rec(b, fast::K_FRAME, 0, |b| {
                    b.extend_from_slice(&tt.to_le_bytes());
                    b.extend_from_slice(&port.to_le_bytes());
                    b.push(flags);
                    b.push(if can { 0 } else { 1 });
                    b.extend_from_slice(&id.to_le_bytes());
                    b.extend_from_slice(&(data.len() as u32).to_le_bytes());
                    b.extend_from_slice(&data);
                });
            } else {
                rec(b, fast::K_JSON, 0, |b| json::write(o, b));
            }
        }
        if b.len() > ring.ring_bytes {
            // too long for the ring: one JSON line on the connection, the head left at 0
            let mut d = Vec::new();
            d.extend_from_slice(format!("{{\"type\":\"done\",\"t\":{t},\"wake\":{wake},\"out\":[").as_bytes());
            for (i, o) in outs.iter().enumerate() {
                if i > 0 {
                    d.push(b',');
                }
                json::write(o, &mut d);
            }
            d.extend_from_slice(b"]}\n");
            self.conn.send(&d);
            return;
        }
        let head = ring.a64(128);
        while head.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), ring.map.as_ptr().add(fast::HEADER + ring.ring_bytes) as *mut u8, b.len()) };
        head.store(b.len() as u64, Ordering::SeqCst);
        if ring.sleeping(0).swap(0, Ordering::SeqCst) == 1 {
            self.conn.send(&[0]);
        }
    }
}

fn rec(b: &mut Vec<u8>, kind: u16, n: u16, body: impl FnOnce(&mut Vec<u8>)) {
    let at = b.len();
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&kind.to_le_bytes());
    b.extend_from_slice(&n.to_le_bytes());
    body(b);
    let len = (b.len() - at) as u32;
    b[at..at + 4].copy_from_slice(&len.to_le_bytes());
    while !b.len().is_multiple_of(8) {
        b.push(0);
    }
}

fn unhex(s: &[u8]) -> Vec<u8> {
    s.chunks(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect()
}

fn v(s: &str) -> Value {
    json::parse(s.as_bytes()).unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let flag = |k: &str| args.iter().any(|a| a == k);
    let period_ns: u64 = opt("--period-us").map(|v| v.parse::<u64>().unwrap() * 1000).unwrap_or(1_000_000);
    let out_name = opt("--out").unwrap_or_else(|| "x".into());
    let in_name = opt("--in").unwrap_or_else(|| "y".into());
    let want_fast = flag("--fast");
    let frames = flag("--frames");
    let log_inputs = flag("--log-inputs");
    let spin = Duration::from_micros(opt("--spin-us").map(|v| v.parse().unwrap()).unwrap_or(20));
    let (r, w): (Box<dyn Read>, Box<dyn Write>) = match opt("--lockstep") {
        None => (Box::new(std::io::stdin()), Box::new(std::io::stdout())),
        Some(addr) => {
            let deadline = Instant::now() + Duration::from_secs(30);
            if let Some(a) = addr.strip_prefix("tcp:") {
                let s = loop {
                    match std::net::TcpStream::connect(a) {
                        Ok(s) => break s,
                        Err(e) if Instant::now() > deadline => panic!("connect {a}: {e}"),
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                };
                s.set_nodelay(true).unwrap();
                (Box::new(s.try_clone().unwrap()), Box::new(s))
            } else if let Some(p) = addr.strip_prefix("unix:") {
                let s = loop {
                    match std::os::unix::net::UnixStream::connect(p) {
                        Ok(s) => break s,
                        Err(e) if Instant::now() > deadline => panic!("connect {p}: {e}"),
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                };
                (Box::new(s.try_clone().unwrap()), Box::new(s))
            } else {
                panic!("--lockstep: tcp:HOST:PORT or unix:PATH");
            }
        }
    };
    let mut node = Node { conn: Conn { r, w, buf: vec![0; 1 << 16], start: 0, end: 0 }, ring: None, spin, ports: Vec::new(), signals_in: Vec::new(), out: Vec::new() };
    let Some(Msg::Json(hello)) = node.recv() else { return };
    let hello = hello.as_obj().unwrap().clone();
    let offered = matches!(hello.get("fast"), Some(Value::Obj(_)));
    let ports = if frames { r#"[{"name":"eth0","kind":"eth"},{"name":"can0","kind":"can"}]"# } else { "[]" };
    let fast_ans = if want_fast && offered { r#","fast":{"layout":1,"transport":"shm"}"# } else { "" };
    node.conn.send(
        format!(
            "{{\"type\":\"done\",\"t\":0,\"wake\":{period_ns},\"out\":[],\"ports\":{ports},\"signals\":{{\"in\":[{{\"name\":\"{in_name}\"}}],\"out\":[{{\"name\":\"{out_name}\"}}]}},\"deterministic\":true{fast_ans}}}\n"
        )
        .as_bytes(),
    );
    let mut n: u64 = 0;
    let mut pending_ring: Option<Ring> = None;
    loop {
        let (t, inputs) = match node.recv() {
            None => return,
            Some(Msg::Json(m)) => {
                let o = m.as_obj().unwrap();
                if !o.get("type").unwrap().is_str("step") {
                    return; // stop
                }
                if let Some(Value::Obj(f)) = o.get("fast") {
                    // the confirmation: answer this step in JSON, then switch
                    let names = |k: &str| match f.get(k) {
                        Some(Value::Arr(a)) => a.iter().map(|x| Str::from_bytes(x.as_str_bytes_opt().unwrap())).collect(),
                        _ => Vec::new(),
                    };
                    node.ports = names("ports");
                    node.signals_in = names("signals_in");
                    pending_ring = Some(Ring::open(&String::from_utf8_lossy(f.get("shm").unwrap().as_str_bytes_opt().unwrap())));
                }
                let t = match o.get("t") {
                    Some(Value::Int(i)) => *i as u64,
                    _ => panic!("step t"),
                };
                let ins = match o.get("in") {
                    Some(Value::Arr(a)) => a.clone(),
                    _ => Vec::new(),
                };
                (t, ins)
            }
            Some(Msg::Kernel(KernelMsg::Step(t, ins))) => (t, ins),
            Some(Msg::Kernel(_)) => return, // stop
        };
        n += 1;
        let x = n as f64 * 0.001;
        let mut outs = Vec::new();
        if log_inputs {
            let mut text = Vec::new();
            json::write(&Value::Arr(inputs.clone()), &mut text);
            let mut o = cosim_kernel::value::Obj::new();
            o.set_str("type", Value::str("log"));
            o.set_str("t", Value::Int(t as i64));
            o.set_str("line", Value::Str(Str::from_bytes(&text)));
            outs.push(Value::Obj(o));
        }
        outs.push(v(&format!("{{\"type\":\"signal\",\"t\":{t},\"name\":\"{out_name}\",\"value\":[{},{},{}]}}", json_f(x), json_f(x * 2.0), json_f(-x))));
        if frames && n.is_multiple_of(3) {
            outs.push(v(&format!("{{\"type\":\"frame\",\"t\":{t},\"port\":\"eth0\",\"kind\":\"eth\",\"data\":\"{}\"}}", "a5".repeat(60 + (n % 5) as usize))));
            outs.push(v(&format!("{{\"type\":\"frame\",\"t\":{t},\"port\":\"can0\",\"kind\":\"can\",\"can_id\":{},\"ext\":true,\"data\":\"0102{:02x}\"}}", 0x123 + n % 7, n % 256)));
        }
        node.send_done(t, t + period_ns, &outs);
        if let Some(r) = pending_ring.take() {
            node.ring = Some(r);
        }
    }
}

fn json_f(x: f64) -> String {
    let mut b = Vec::new();
    json::write_float(x, &mut b);
    String::from_utf8(b).unwrap()
}
