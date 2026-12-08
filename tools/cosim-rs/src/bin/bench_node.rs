//! A minimal lock-step node for measuring the kernel: it asks to be woken every `--period-us`,
//! publishes one signal (`--out NAME`, a 3-float vector) every step and takes one in (`--in
//! NAME`). It does no work of its own, so a round's wall time is the kernel's plus the
//! messages' trip.
//!
//!     cosim-bench-node [--lockstep tcp:HOST:PORT | unix:PATH] [--period-us N] [--out A] [--in B]

use std::io::{BufRead, BufReader, Read, Write};

fn field_i64(line: &[u8], key: &[u8]) -> Option<i64> {
    let p = line.windows(key.len()).position(|w| w == key)? + key.len();
    let s = &line[p..];
    let end = s.iter().position(|c| !(c.is_ascii_digit() || *c == b'-')).unwrap_or(s.len());
    std::str::from_utf8(&s[..end]).ok()?.parse().ok()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let period_ns: i64 = opt("--period-us").map(|v| v.parse::<i64>().unwrap() * 1000).unwrap_or(1_000_000);
    let out_name = opt("--out").unwrap_or_else(|| "x".into());
    let in_name = opt("--in").unwrap_or_else(|| "y".into());
    let (r, mut w): (Box<dyn Read>, Box<dyn Write>) = match opt("--lockstep") {
        None => (Box::new(std::io::stdin()), Box::new(std::io::stdout())),
        Some(addr) => {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            if let Some(a) = addr.strip_prefix("tcp:") {
                let s = loop {
                    match std::net::TcpStream::connect(a) {
                        Ok(s) => break s,
                        Err(e) if std::time::Instant::now() > deadline => panic!("connect {a}: {e}"),
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                    }
                };
                s.set_nodelay(true).unwrap();
                (Box::new(s.try_clone().unwrap()), Box::new(s))
            } else if let Some(p) = addr.strip_prefix("unix:") {
                let s = loop {
                    match std::os::unix::net::UnixStream::connect(p) {
                        Ok(s) => break s,
                        Err(e) if std::time::Instant::now() > deadline => panic!("connect {p}: {e}"),
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                    }
                };
                (Box::new(s.try_clone().unwrap()), Box::new(s))
            } else {
                panic!("--lockstep: tcp:HOST:PORT or unix:PATH");
            }
        }
    };
    let mut r = BufReader::with_capacity(1 << 16, r);
    let mut line = Vec::new();
    let mut out = Vec::with_capacity(512);
    let mut n: u64 = 0;
    loop {
        line.clear();
        if r.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
            return;
        }
        out.clear();
        if line.starts_with(b"{\"type\":\"hello\"") {
            writeln!(
                out,
                "{{\"type\":\"done\",\"t\":0,\"wake\":{period_ns},\"out\":[],\"ports\":[],\"signals\":{{\"in\":[{{\"name\":\"{in_name}\"}}],\"out\":[{{\"name\":\"{out_name}\"}}]}},\"deterministic\":true}}"
            )
            .unwrap();
        } else if line.starts_with(b"{\"type\":\"step\"") {
            let t = field_i64(&line, b"\"t\":").unwrap();
            n += 1;
            let v = n as f64 * 0.001;
            writeln!(
                out,
                "{{\"type\":\"done\",\"t\":{t},\"wake\":{},\"out\":[{{\"type\":\"signal\",\"t\":{t},\"name\":\"{out_name}\",\"value\":[{v},{},{}]}}]}}",
                t + period_ns,
                v * 2.0,
                -v
            )
            .unwrap();
        } else {
            return; // stop
        }
        w.write_all(&out).unwrap();
        w.flush().unwrap();
    }
}
