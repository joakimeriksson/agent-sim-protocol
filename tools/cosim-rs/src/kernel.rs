//! The kernel: topology, hello, rounds, routing, stop, and the run directory -- kernel.py's
//! `load_topology` and `Kernel`, decision for decision. See tools/cosim/kernel.py for the
//! protocol and the time model; comments here only mark where the port has to take care.

use crate::codec::{Codec, JsonLines};
use crate::fast::{self, Ring};
use crate::transport::FastIn;
use crate::json;
use crate::transport::{open_link, Link};
use crate::util;
use crate::value::{floor_div, int_value, py_float, py_int, py_repr, py_str, py_str_bytes, str_repr, trunc_chars, Obj, Str, Value};
use crate::yaml;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const PROTOCOL: &str = "agent-sim/0.3";
pub const SIMULATOR: &str = "cosim";

#[derive(Debug)]
pub enum KErr {
    /// exit 2: the topology or a node's declaration is invalid
    Config(String),
    /// exit 4: a node failed
    Node(String),
    /// exit 6: the wall timeout
    Wall(String),
}

impl KErr {
    pub fn code(&self) -> i32 {
        match self {
            KErr::Config(_) => 2,
            KErr::Node(_) => 4,
            KErr::Wall(_) => 6,
        }
    }
    pub fn msg(&self) -> &str {
        match self {
            KErr::Config(m) | KErr::Node(m) | KErr::Wall(m) => m,
        }
    }
}

// ----------------------------------------------------------------------------- topology

fn endpoint(s: &Value, what: &str) -> Result<(String, String), KErr> {
    match s {
        Value::Str(st) if st.as_bytes().contains(&b'.') => {
            let t = st.lossy();
            let (n, p) = t.split_once('.').unwrap();
            Ok((n.to_string(), p.to_string()))
        }
        _ => Err(KErr::Config(format!("{what}: expected NODE.PORT, got {}", py_repr(s)))),
    }
}

fn os_error(e: &std::io::Error, path: &str) -> String {
    match e.raw_os_error() {
        Some(n) => {
            let s = e.to_string();
            let msg = s.split(" (os error").next().unwrap_or(&s).to_string();
            format!("[Errno {n}] {msg}: {}", str_repr(path.as_bytes()))
        }
        None => e.to_string(),
    }
}

/// kernel.py's `load_topology`.
pub fn load_topology(path_arg: &str) -> Result<Obj, KErr> {
    let path = util::py_path(path_arg);
    let text = std::fs::read(path_arg).map_err(|e| KErr::Config(format!("{path}: {}", os_error(&e, &path))))?;
    let topo = yaml::load(&text).map_err(|e| KErr::Config(format!("{path}: {e}")))?;
    let mut topo = match topo {
        Value::Obj(o) if matches!(o.get("nodes"), Some(Value::Obj(n)) if !n.is_empty()) => o,
        _ => return Err(KErr::Config(format!("{path}: a topology is a mapping with a non-empty `nodes` mapping"))),
    };
    if !topo.contains("name") {
        topo.set_str("name", Value::str(&util::py_stem(path_arg)));
    }
    if !topo.contains("slice_us") {
        topo.set_str("slice_us", Value::Int(1000));
    }
    if !topo.contains("seed") {
        topo.set_str("seed", Value::Int(0));
    }
    match topo.get("slice_us").unwrap().int_like() {
        Some(v) if v > 0 => {}
        _ => return Err(KErr::Config("slice_us must be a positive integer".into())),
    }
    if !topo.contains("rounds") {
        topo.set_str("rounds", Value::str("wake"));
    }
    let rounds = topo.get("rounds").unwrap();
    if !(rounds.is_str("wake") || rounds.is_str("whole")) {
        return Err(KErr::Config(format!("rounds must be wake (a slice ends at the earliest wake) or whole, not {}", py_repr(rounds))));
    }
    let nodes = topo.get("nodes").unwrap().as_obj().unwrap();
    let has_node = |n: &str| nodes.contains(n);
    let list = |key: &str| -> Result<Vec<Value>, KErr> {
        match topo.get(key) {
            None => Ok(Vec::new()),
            Some(v) => v.py_iter().ok_or_else(|| KErr::Config(format!("{key}: expected a list, got {}", py_repr(v)))),
        }
    };
    for w in list("wires")? {
        let ok = matches!(&w, Value::Arr(a) if a.len() == 2 || a.len() == 3);
        if !ok {
            return Err(KErr::Config(format!("wires: each entry is [A.port, B.port] or [A.port, B.port, {{options}}], got {}", py_repr(&w))));
        }
        let Value::Arr(a) = &w else { unreachable!() };
        for end in &a[..2] {
            let (n, _) = endpoint(end, "wires")?;
            if !has_node(&n) {
                return Err(KErr::Config(format!("wires: {}: no node {}", py_str(end), str_repr(n.as_bytes()))));
            }
        }
    }
    for sg in list("signals")? {
        let ok = matches!(&sg, Value::Arr(a) if a.len() == 2);
        if !ok {
            return Err(KErr::Config(format!("signals: each entry is [SRC.name, DST.name], got {}", py_repr(&sg))));
        }
        let Value::Arr(a) = &sg else { unreachable!() };
        for end in a {
            let (n, _) = endpoint(end, "signals")?;
            if !has_node(&n) {
                return Err(KErr::Config(format!("signals: {}: no node {}", py_str(end), str_repr(n.as_bytes()))));
            }
        }
    }
    Ok(topo)
}

// ----------------------------------------------------------------------------- state

pub struct Wire {
    a: (usize, Str),
    b: (usize, Str),
    kind: Str,
    baud: Option<Value>,
    rate_bps: Option<i128>,
    overhead_bytes: i128,
    delay_ns: i128,
    pace: bool,
    /// per source node: ns the line is busy until; bytes; frames (in first-use order)
    line_free: Vec<(usize, i128)>,
    bytes: Vec<(usize, i128)>,
    frames: Vec<(usize, i128)>,
}

fn bump(v: &mut Vec<(usize, i128)>, k: usize, by: i128) {
    match v.iter_mut().find(|(n, _)| *n == k) {
        Some(e) => e.1 += by,
        None => v.push((k, by)),
    }
}

fn get_or0(v: &[(usize, i128)], k: usize) -> i128 {
    v.iter().find(|(n, _)| *n == k).map(|e| e.1).unwrap_or(0)
}

fn put(v: &mut Vec<(usize, i128)>, k: usize, x: i128) {
    match v.iter_mut().find(|(n, _)| *n == k) {
        Some(e) => e.1 = x,
        None => v.push((k, x)),
    }
}

struct Pending {
    t: i64,
    seq: u64,
    ev: Value,
}
impl PartialEq for Pending {
    fn eq(&self, o: &Self) -> bool {
        self.t == o.t && self.seq == o.seq
    }
}
impl Eq for Pending {}
impl PartialOrd for Pending {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Pending {
    // BinaryHeap is a max-heap: the earliest (t, seq) is the greatest
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (o.t, o.seq).cmp(&(self.t, self.seq))
    }
}

pub struct Node {
    pub name: String,
    name_json: Vec<u8>,
    pub index: usize,
    spec: Obj,
    link: Option<Link>,
    codec: Box<dyn Codec>,
    /// declared ports: name -> kind (dict order)
    ports: Vec<(Str, Str)>,
    /// this node's wire ends from the topology: port -> wire
    port_wire: Vec<(Str, usize)>,
    signals_in: Vec<Str>,
    signals_out: Vec<Str>,
    /// signal name -> sinks (node, name), from the topology
    sinks: Vec<(Str, Vec<(usize, Str)>)>,
    deterministic: bool,
    wake: Option<i64>,
    t: i64,
    exchanges: u64,
    pending: BinaryHeap<Pending>,
    late_stamps: u64,
    undeclared: u64,
    exit_code: Option<i32>,
    fast: Fast,
    /// the declared port names in order: the fast path's port numbers
    port_names: Vec<Str>,
    /// messages over the ring / as JSON lines while on the fast path (both directions)
    fast_msgs: (u64, u64),
}

/// Where a node stands on the fast path (FAST_PATH.md §1).
enum Fast {
    /// JSON only
    Off,
    /// it asked in its hello done; its ring exists; the first step will confirm it
    Asked(Ring),
    /// the confirming step went out; its done comes as JSON
    Confirming(Ring),
    /// step, done and stop travel as layout-1 records on the ring
    On(Ring),
}

impl Fast {
    fn ring(&self) -> Option<&Ring> {
        match self {
            Fast::Off => None,
            Fast::Asked(r) | Fast::Confirming(r) | Fast::On(r) => Some(r),
        }
    }
}

fn without_fast(o: &Obj) -> Obj {
    Obj(o.0.iter().filter(|(k, _)| k.as_bytes() != b"fast").cloned().collect())
}

fn sat64(x: i128) -> i64 {
    x.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

fn into_iter_py(v: Option<Value>) -> Option<Vec<Value>> {
    match v {
        None => Some(Vec::new()),
        Some(Value::Arr(a)) => Some(a),
        Some(other) => other.py_iter(),
    }
}

/// Python's `bytes.fromhex(s).hex()`: whitespace between bytes skipped, lowercase out.
/// Returns the normalised hex (None when `s` already is) and the byte count.
fn norm_hex(s: &[u8]) -> Result<(Option<Vec<u8>>, usize), String> {
    if s.len().is_multiple_of(2) && s.iter().all(|&c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
        return Ok((None, s.len() / 2));
    }
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
            i += 1;
            continue;
        }
        let hi = (c as char).to_digit(16);
        let lo = s.get(i + 1).and_then(|&d| (d as char).to_digit(16));
        match (hi, lo) {
            (Some(h), Some(l)) => {
                out.push(b"0123456789abcdef"[h as usize]);
                out.push(b"0123456789abcdef"[l as usize]);
                i += 2;
            }
            (Some(_), None) => return Err(format!("non-hexadecimal number found in fromhex() arg at position {}", i + 1)),
            _ => return Err(format!("non-hexadecimal number found in fromhex() arg at position {i}")),
        }
    }
    let n = out.len() / 2;
    Ok((Some(out), n))
}

pub struct Kernel {
    topo: Obj,
    record_session: bool,
    reply_timeout_s: Option<f64>,
    pub run_dir: String,
    slice_ns: i64,
    whole: bool,
    until_ns: Option<i64>,
    wall_timeout_s: Option<f64>,
    connect_timeout_s: f64,
    pub nodes: Vec<Node>,
    wires: Vec<Wire>,
    pub t: i64,
    pub seq: u64,
    in_seq: u64,
    pub steps: u64,
    step_wall_sum: u128,
    step_wall_n: u64,
    step_wall_max: u64,
    events: Option<BufWriter<File>>,
    session: Option<BufWriter<File>>,
    compare: Option<BufReader<File>>,
    compare_set: bool,
    compare_line: u64,
    pub divergence: Option<String>,
    compare_path: Option<String>,
    started: Instant,
    observations: Vec<Value>,
    repo: PathBuf,
    // reused buffers
    wbuf: Vec<u8>,
    sbuf: Vec<u8>,
    ebuf: Vec<u8>,
    rbuf: Vec<u8>,
    inputs: Vec<Value>,
    due: Vec<usize>,
    offer_fast: bool,
    spin: std::time::Duration,
    fbuf: Vec<u8>,
    /// --snapshot-at: the first round boundary at or after it saves the run to `snapshot_dir`
    snapshot_at: Option<i64>,
    snapshot_dir: String,
    /// --restore: kernel.json of a snapshot, and its directory
    restore: Option<(Obj, PathBuf)>,
    /// --restore as the command line gave it (config.effective.yaml records that)
    restore_arg: Option<String>,
}

pub struct Options {
    pub until_ns: Option<i64>,
    pub wall_timeout_s: Option<f64>,
    pub compare: Option<String>,
    pub connect_timeout_s: f64,
    pub reply_timeout_s: Option<f64>,
    pub record_session: bool,
    /// never offer the fast path (--json-only)
    pub json_only: bool,
    /// save the run at the first round boundary at or after this (--snapshot-at)
    pub snapshot_at_ns: Option<i64>,
    /// where (--snapshot-dir; default RUN_DIR/snapshot)
    pub snapshot_dir: Option<String>,
    /// go on from a snapshot directory (--restore)
    pub restore: Option<String>,
}

/// The snapshot directory's kernel file and its format.
pub const SNAPSHOT_FILE: &str = "kernel.json";
const SNAPSHOT_FORMAT: &str = "cosim-snapshot-1";

impl Kernel {
    pub fn new(topo: Obj, run_dir: &str, o: Options) -> Result<Kernel, KErr> {
        let started = Instant::now();
        let slice_ns = sat64(topo.get("slice_us").unwrap().int_like().unwrap() * 1000);
        let whole = topo.get("rounds").unwrap().is_str("whole");
        let mut nodes: Vec<Node> = Vec::new();
        for (i, (name, spec)) in topo.get("nodes").unwrap().as_obj().unwrap().0.iter().enumerate() {
            let Value::Obj(spec) = spec else {
                return Err(KErr::Config(format!("node {}: expected a mapping", name.lossy())));
            };
            let mut name_json = Vec::new();
            json::write_str(name.as_bytes(), &mut name_json);
            nodes.push(Node {
                name: name.lossy(),
                name_json,
                index: i + 1,
                spec: spec.clone(),
                link: None,
                codec: Box::new(JsonLines),
                ports: Vec::new(),
                port_wire: Vec::new(),
                signals_in: Vec::new(),
                signals_out: Vec::new(),
                sinks: Vec::new(),
                deterministic: true,
                wake: None,
                t: 0,
                exchanges: 0,
                pending: BinaryHeap::new(),
                late_stamps: 0,
                undeclared: 0,
                exit_code: None,
                fast: Fast::Off,
                port_names: Vec::new(),
                fast_msgs: (0, 0),
            });
        }
        let idx = |nodes: &[Node], n: &str| nodes.iter().position(|x| x.name == n).unwrap();
        let mut wires: Vec<Wire> = Vec::new();
        let empty = Obj::new();
        for w in topo.get("wires").and_then(|v| v.py_iter()).unwrap_or_default() {
            let Value::Arr(w) = w else { unreachable!() };
            let opts = if w.len() == 3 {
                match &w[2] {
                    Value::Obj(o) => o,
                    other => return Err(KErr::Config(format!("wires: options must be a mapping, got {}", py_repr(other)))),
                }
            } else {
                &empty
            };
            let cfg = |e: String| KErr::Config(format!("wires: {e}"));
            let (an, ap) = endpoint(&w[0], "wires")?;
            let (bn, bp) = endpoint(&w[1], "wires")?;
            let delay_ns = py_int(opts.get("delay_us").unwrap_or(&Value::Int(0))).map_err(cfg)? * 1000;
            let rate_bps = match opts.get("rate_bps") {
                Some(v) if v.truthy() => {
                    let f = py_float(v).map_err(cfg)?;
                    Some(py_int(&Value::Float(f)).map_err(cfg)?)
                }
                _ => None,
            };
            let overhead_bytes = py_int(opts.get("overhead_bytes").unwrap_or(&Value::Int(0))).map_err(cfg)?;
            let pace = opts.get("pace").map(|v| v.truthy()).unwrap_or(true);
            let wi = wires.len();
            let ends = [(idx(&nodes, &an), ap), (idx(&nodes, &bn), bp)];
            for (n, p) in &ends {
                if nodes[*n].port_wire.iter().any(|(q, _)| q.eq_str(p)) {
                    return Err(KErr::Config(format!("wires: {}.{} is on two wires", nodes[*n].name, p)));
                }
                nodes[*n].port_wire.push((Str::new(p), wi));
            }
            let [(a_n, a_p), (b_n, b_p)] = ends;
            wires.push(Wire {
                a: (a_n, Str::new(&a_p)),
                b: (b_n, Str::new(&b_p)),
                kind: Str::lit(""),
                baud: opts.get_nn("baud").cloned(),
                rate_bps,
                overhead_bytes,
                delay_ns,
                pace,
                line_free: Vec::new(),
                bytes: Vec::new(),
                frames: Vec::new(),
            });
        }
        for sg in topo.get("signals").and_then(|v| v.py_iter()).unwrap_or_default() {
            let Value::Arr(sg) = sg else { unreachable!() };
            let (sn, sname) = endpoint(&sg[0], "signals")?;
            let (dn, dname) = endpoint(&sg[1], "signals")?;
            let (si, di) = (idx(&nodes, &sn), idx(&nodes, &dn));
            let sinks = &mut nodes[si].sinks;
            let entry = match sinks.iter().position(|(n, _)| n.eq_str(&sname)) {
                Some(p) => p,
                None => {
                    sinks.push((Str::new(&sname), Vec::new()));
                    sinks.len() - 1
                }
            };
            sinks[entry].1.push((di, Str::new(&dname)));
        }
        let restore = match &o.restore {
            None => None,
            Some(d) => {
                let dir = PathBuf::from(d);
                let path = dir.join(SNAPSHOT_FILE);
                let text = std::fs::read(&path).map_err(|e| KErr::Config(format!("--restore: {}", os_error(&e, &path.display().to_string()))))?;
                let v = json::parse(&text).map_err(|e| KErr::Config(format!("--restore: {}: {}", path.display(), e.describe(&text))))?;
                let Value::Obj(st) = v else { return Err(KErr::Config(format!("--restore: {}: not an object", path.display()))) };
                if !st.get("format").is_some_and(|f| f.is_str(SNAPSHOT_FORMAT)) {
                    return Err(KErr::Config(format!("--restore: {}: not a {SNAPSHOT_FORMAT} snapshot", path.display())));
                }
                let saved: Vec<String> = st.get("nodes").and_then(|n| n.py_iter()).unwrap_or_default().iter().filter_map(|n| n.as_obj().and_then(|o| o.get("name")).map(py_str)).collect();
                let ours: Vec<String> = nodes.iter().map(|n| n.name.clone()).collect();
                if saved != ours {
                    return Err(KErr::Config(format!("--restore: the snapshot has nodes {saved:?}, the topology {ours:?}")));
                }
                let slice = st.get("slice_ns").and_then(|v| v.int_like());
                if slice != Some(slice_ns as i128) {
                    return Err(KErr::Config(format!("--restore: the snapshot's slice is {slice:?} ns, the topology's {slice_ns}")));
                }
                let saved_rounds = st.get("rounds").map(py_str).unwrap_or_else(|| "wake".to_string());
                let our_rounds = if whole { "whole" } else { "wake" };
                if saved_rounds != our_rounds {
                    return Err(KErr::Config(format!("--restore: the snapshot's rounds are {saved_rounds}, the topology's {our_rounds}")));
                }
                Some((st, std::fs::canonicalize(&dir).unwrap_or(dir)))
            }
        };
        let compare = match &o.compare {
            Some(p) => Some(BufReader::with_capacity(1 << 16, File::open(p).map_err(|e| KErr::Config(format!("--compare: {}", os_error(&e, p))))?)),
            None => None,
        };
        Ok(Kernel {
            topo,
            record_session: o.record_session,
            reply_timeout_s: o.reply_timeout_s,
            run_dir: run_dir.to_string(),
            slice_ns,
            whole,
            until_ns: o.until_ns,
            wall_timeout_s: o.wall_timeout_s,
            connect_timeout_s: o.connect_timeout_s,
            nodes,
            wires,
            t: 0,
            seq: restore.as_ref().and_then(|(st, _)| st.get("seq").and_then(|v| v.int_like())).unwrap_or(0) as u64,
            in_seq: 0,
            steps: 0,
            step_wall_sum: 0,
            step_wall_n: 0,
            step_wall_max: 0,
            events: None,
            session: None,
            compare_set: compare.is_some(),
            compare_path: o.compare.clone(),
            compare,
            compare_line: 0,
            divergence: None,
            started,
            observations: Vec::new(),
            repo: util::repo_dir(),
            wbuf: Vec::with_capacity(1 << 12),
            sbuf: Vec::with_capacity(1 << 12),
            ebuf: Vec::with_capacity(1 << 12),
            rbuf: Vec::new(),
            inputs: Vec::new(),
            due: Vec::new(),
            offer_fast: !o.json_only,
            spin: std::time::Duration::from_micros(std::env::var("COSIM_FAST_SPIN_US").ok().and_then(|v| v.parse().ok()).unwrap_or(10)),
            fbuf: Vec::with_capacity(1 << 12),
            snapshot_at: o.snapshot_at_ns,
            snapshot_dir: o.snapshot_dir.unwrap_or_else(|| format!("{run_dir}/snapshot")),
            restore_arg: o.restore.clone(),
            restore,
        })
    }

    // ---- recording

    /// events.ndjson: {type, t, node, seq, ...the rest of the output}.
    fn event(&mut self, ni: usize, ev: &Obj) {
        self.seq += 1;
        let ty = ev.get("type").unwrap();
        if !self.observations.contains(ty) {
            self.observations.push(ty.clone());
        }
        let b = &mut self.ebuf;
        b.clear();
        b.extend_from_slice(b"{\"type\":");
        json::write(ty, b);
        b.extend_from_slice(b",\"t\":");
        match ev.get("t").unwrap() {
            Value::Bool(x) => b.push(if *x { b'1' } else { b'0' }),
            v => json::write(v, b),
        }
        b.extend_from_slice(b",\"node\":");
        json::write_i64(self.nodes[ni].index as i64, b);
        b.extend_from_slice(b",\"seq\":");
        json::write_i64(self.seq as i64, b);
        for (k, v) in &ev.0 {
            if !matches!(k.as_bytes(), b"type" | b"t" | b"node" | b"seq") {
                b.push(b',');
                json::write_str(k.as_bytes(), b);
                b.push(b':');
                json::write(v, b);
            }
        }
        b.extend_from_slice(b"}\n");
        if let Some(f) = self.events.as_mut() {
            let _ = f.write_all(b);
        }
    }

    fn session_wanted(&self) -> bool {
        self.session.is_some() || self.compare.is_some()
    }

    /// Writes sbuf (one session line, no newline) to session.ndjson and compares it.
    fn session_flush(&mut self) {
        if let Some(f) = self.session.as_mut() {
            let _ = f.write_all(&self.sbuf);
            let _ = f.write_all(b"\n");
        }
        if self.divergence.is_some() {
            return;
        }
        if let Some(r) = self.compare.as_mut() {
            self.rbuf.clear();
            let n = r.read_until(b'\n', &mut self.rbuf).unwrap_or(0);
            self.compare_line += 1;
            let mut rf: &[u8] = &self.rbuf;
            while let Some(x) = rf.strip_suffix(b"\n") {
                rf = x;
                if let Some(y) = rf.strip_suffix(b"\r") {
                    rf = y; // universal newlines: \r\n is \n
                }
            }
            if rf != &self.sbuf[..] {
                let refs = String::from_utf8_lossy(rf);
                let live = String::from_utf8_lossy(&self.sbuf);
                let r = if n == 0 { "end of recording".to_string() } else { trunc_chars(&refs, 160).trim_end().to_string() };
                self.divergence = Some(format!("line {}: {} | live: {}", self.compare_line, r, trunc_chars(&live, 160)));
            }
        }
    }

    fn session_prefix(&mut self, dir: &str, ni: usize) {
        let b = &mut self.sbuf;
        b.clear();
        b.extend_from_slice(b"{\"dir\":\"");
        b.extend_from_slice(dir.as_bytes());
        b.extend_from_slice(b"\",\"node\":");
        b.extend_from_slice(&self.nodes[ni].name_json);
    }

    /// session.ndjson: {"dir": dir, "node": name, **msg}.
    fn session_obj(&mut self, dir: &str, ni: usize, msg: &Obj) {
        if !self.session_wanted() {
            return;
        }
        if msg.contains("dir") || msg.contains("node") {
            // a key of the message replaces ours in place, as in the Python dict
            let mut m = Obj::with_capacity(msg.len() + 2);
            m.set_str("dir", Value::str(dir));
            m.set_str("node", Value::str(&self.nodes[ni].name));
            for (k, v) in &msg.0 {
                m.set(k.clone(), v.clone());
            }
            self.sbuf.clear();
            json::write_obj(&m, &mut self.sbuf);
        } else {
            self.session_prefix(dir, ni);
            for (k, v) in &msg.0 {
                self.sbuf.push(b',');
                json::write_str(k.as_bytes(), &mut self.sbuf);
                self.sbuf.push(b':');
                json::write(v, &mut self.sbuf);
            }
            self.sbuf.push(b'}');
        }
        self.session_flush();
    }

    /// The session line of the step just encoded in wbuf.
    fn session_step(&mut self, ni: usize, t: i64, splice: bool) {
        if !self.session_wanted() {
            return;
        }
        let range = if splice { self.nodes[ni].codec.json_range(&self.wbuf) } else { None };
        self.session_prefix("out", ni);
        match range {
            Some(r) if r.len() > 2 && self.wbuf[r.start] == b'{' => {
                self.sbuf.push(b',');
                self.sbuf.extend_from_slice(&self.wbuf[r.start + 1..r.end]);
            }
            _ => {
                self.sbuf.extend_from_slice(b",\"type\":\"step\",\"t\":");
                json::write_i64(t, &mut self.sbuf);
                self.sbuf.extend_from_slice(b",\"in\":[");
                for (i, ev) in self.inputs.iter().enumerate() {
                    if i > 0 {
                        self.sbuf.push(b',');
                    }
                    json::write(ev, &mut self.sbuf);
                }
                self.sbuf.extend_from_slice(b"]}");
            }
        }
        self.session_flush();
    }

    // ---- protocol

    fn send_obj(&mut self, ni: usize, msg: &Obj) -> Result<(), KErr> {
        self.wbuf.clear();
        let node = &mut self.nodes[ni];
        node.codec.encode(msg, &mut self.wbuf);
        node.link.as_mut().unwrap().send(&self.wbuf)
    }

    fn recv(&mut self, ni: usize, expect: &str) -> Result<Obj, KErr> {
        let node = &mut self.nodes[ni];
        let link = node.link.as_mut().unwrap();
        let frame = link.recv(expect)?;
        let msg = match node.codec.decode(frame) {
            Ok(m) => m,
            Err(e) => {
                let line = String::from_utf8_lossy(frame);
                return Err(KErr::Node(format!("node {}: malformed line ({}): {}", node.name, e, str_repr(trunc_chars(&line, 120).as_bytes()))));
            }
        };
        match msg {
            Value::Obj(o) if o.get("type").is_some_and(|t| t.is_str(expect)) => Ok(o),
            other => {
                let s = py_str(&other);
                Err(KErr::Node(format!("node {}: expected {}, got {}", node.name, expect, trunc_chars(&s, 120))))
            }
        }
    }

    fn wake_of(&self, ni: usize, done: &Obj) -> Result<Option<i64>, KErr> {
        match done.get("wake") {
            None | Some(Value::Null) => Ok(None),
            Some(w) => match w.int_like() {
                Some(v) if v >= 0 => Ok(Some(sat64(v))),
                _ => Err(KErr::Node(format!("node {}: wake must be an integer ns or null, got {}", self.nodes[ni].name, py_repr(w)))),
            },
        }
    }

    pub fn hello(&mut self) -> Result<(), KErr> {
        // a restored run: each node starts at its own t in the snapshot, with its file in its
        // environment (COSIM_RESTORE)
        let mut start_t = vec![0i64; self.nodes.len()];
        let mut spawn_spec: Vec<Option<Obj>> = (0..self.nodes.len()).map(|_| None).collect();
        if let Some((st, dir)) = &self.restore {
            for (ni, n) in st.get("nodes").and_then(|v| v.py_iter()).unwrap_or_default().iter().enumerate() {
                let n = n.as_obj().unwrap();
                start_t[ni] = n.get("t").and_then(|v| v.int_like()).map(sat64).unwrap_or(0);
                let file = dir.join(n.get("file").map(py_str).unwrap_or_default());
                let mut env = match self.nodes[ni].spec.get("env") {
                    Some(Value::Obj(o)) => o.clone(),
                    _ => Obj::new(),
                };
                env.set_str("COSIM_RESTORE", Value::str(&file.display().to_string()));
                // for the spawn only: config.effective.yaml keeps the topology's env and
                // records `restore` as the command line gave it
                let mut spec = self.nodes[ni].spec.clone();
                spec.set_str("env", Value::Obj(env));
                spawn_spec[ni] = Some(spec);
            }
        }
        for ni in 0..self.nodes.len() {
            let spec = spawn_spec[ni].take().unwrap_or_else(|| self.nodes[ni].spec.clone());
            let link = open_link(&self.nodes[ni].name, &spec, &self.run_dir, self.connect_timeout_s, self.reply_timeout_s)?;
            self.nodes[ni].link = Some(link);
        }
        let roster: Vec<Value> = self
            .nodes
            .iter()
            .map(|n| {
                let mut o = Obj::with_capacity(2);
                o.set_str("id", Value::Int(n.index as i64));
                o.set_str("name", Value::str(&n.name));
                Value::Obj(o)
            })
            .collect();
        for ni in 0..self.nodes.len() {
            let n = &self.nodes[ni];
            let args = match n.spec.get("args") {
                Some(a) if a.truthy() => a.clone(),
                _ => Value::Obj(Obj::new()),
            };
            let mut msg = Obj::with_capacity(9);
            msg.set_str("type", Value::str("hello"));
            msg.set_str("proto", Value::Int(1));
            msg.set_str("id", Value::Int(n.index as i64));
            msg.set_str("name", Value::str(&n.name));
            msg.set_str("seed", self.topo.get("seed").unwrap().clone());
            msg.set_str("args", args);
            msg.set_str("slice_ns", Value::Int(self.slice_ns));
            msg.set_str("t", Value::Int(start_t[ni]));
            msg.set_str("nodes", Value::Arr(roster.clone()));
            if self.offer_fast {
                let mut f = Obj::with_capacity(2);
                f.set_str("layouts", Value::Arr(vec![Value::Int(1)]));
                f.set_str("transports", Value::Arr(vec![Value::str("shm")]));
                msg.set_str("fast", Value::Obj(f));
            }
            self.send_obj(ni, &msg)?;
            // the logs are the same whichever path a node takes (and as kernel.py's)
            self.session_obj("out", ni, &without_fast(&msg));
        }
        for ni in 0..self.nodes.len() {
            let mut done = self.recv(ni, "done")?;
            if self.offer_fast && done.contains("fast") {
                self.session_obj("in", ni, &without_fast(&done));
            } else {
                self.session_obj("in", ni, &done);
            }
            let name = self.nodes[ni].name.clone();
            let bad_ports = |p: &Value| KErr::Node(format!("node {name}: ports must be [{{name, kind}}], got {}", py_repr(p)));
            let ports = done.get("ports").cloned();
            for p in into_iter_py(ports.clone()).ok_or_else(|| bad_ports(ports.as_ref().unwrap()))? {
                let Value::Obj(po) = &p else { return Err(bad_ports(&p)) };
                let Some(pn) = po.get("name") else { return Err(bad_ports(&p)) };
                let kind = match po.get("kind") {
                    None => Str::lit("serial"),
                    Some(k) => Str::from_bytes(&py_str_bytes(k)),
                };
                let pname = Str::from_bytes(&py_str_bytes(pn));
                let node = &mut self.nodes[ni];
                match node.ports.iter_mut().find(|(k, _)| *k == pname) {
                    Some(e) => e.1 = kind,
                    None => node.ports.push((pname, kind)),
                }
            }
            let sig = match done.get("signals") {
                Some(s) if s.truthy() => match s {
                    Value::Obj(o) => o.clone(),
                    other => return Err(KErr::Node(format!("node {name}: signals must be {{in: [...], out: [...]}}, got {}", py_repr(other)))),
                },
                _ => Obj::new(),
            };
            for (dir, which) in [("in", 0), ("out", 1)] {
                let v = sig.get(dir).cloned();
                let items = into_iter_py(v).ok_or_else(|| KErr::Node(format!("node {name}: signals.{dir} must be a list")))?;
                let mut names: Vec<Str> = Vec::new();
                for s in items {
                    let n = s.as_obj().and_then(|o| o.get("name")).ok_or_else(|| KErr::Node(format!("node {name}: a signal must be {{name, ...}}, got {}", py_repr(&s))))?;
                    let n = Str::from_bytes(&py_str_bytes(n));
                    if !names.contains(&n) {
                        names.push(n);
                    }
                }
                if which == 0 {
                    self.nodes[ni].signals_in = names;
                } else {
                    self.nodes[ni].signals_out = names;
                }
            }
            self.nodes[ni].deterministic = done.get("deterministic").map(|v| v.truthy()).unwrap_or(true);
            self.nodes[ni].wake = self.wake_of(ni, &done)?;
            if self.offer_fast {
                self.agree_fast(ni, &done);
            }
            let mut ma = Obj::with_capacity(3);
            ma.set_str("type", Value::str("mote_added"));
            ma.set_str("t", Value::Int(start_t[ni]));
            ma.set_str("name", Value::str(&name));
            self.event(ni, &ma);
            let out = take_key(&mut done, "out");
            let outs = into_iter_py(out).ok_or_else(|| KErr::Node(format!("node {name}: out must be a list")))?;
            for ev in outs {
                self.accept(ni, ev, start_t[ni], start_t[ni])?;
            }
        }
        self.validate()?;
        self.restore_state()
    }

    fn validate(&mut self) -> Result<(), KErr> {
        for wi in 0..self.wires.len() {
            let mut kinds: Vec<Str> = Vec::new();
            for (n, p) in [self.wires[wi].a.clone(), self.wires[wi].b.clone()] {
                let node = &self.nodes[n];
                match node.ports.iter().find(|(k, _)| *k == p) {
                    Some((_, kind)) => kinds.push(kind.clone()),
                    None => {
                        let mut names: Vec<&Str> = node.ports.iter().map(|(k, _)| k).collect();
                        names.sort();
                        let has = if names.is_empty() {
                            "none".to_string()
                        } else {
                            py_repr(&Value::Arr(names.into_iter().map(|s| Value::Str(s.clone())).collect()))
                        };
                        return Err(KErr::Config(format!(
                            "wires: {n}.{p}: node {n} declares no port {pr} (it has {has})",
                            n = node.name,
                            p = p.lossy(),
                            pr = str_repr(p.as_bytes())
                        )));
                    }
                }
            }
            let w = &self.wires[wi];
            let end = |e: &(usize, Str)| format!("{}.{}", self.nodes[e.0].name, e.1.lossy());
            if kinds[0] != kinds[1] {
                return Err(KErr::Config(format!("wires: {} is {} but {} is {}", end(&w.a), kinds[0].lossy(), end(&w.b), kinds[1].lossy())));
            }
            let msg = format!("wires: {} <-> {}: a serial wire needs a baud (or pace: false)", end(&w.a), end(&w.b));
            let needs_baud = kinds[0].eq_str("serial") && w.pace && !w.baud.as_ref().is_some_and(|b| b.truthy());
            self.wires[wi].kind = kinds[0].clone();
            if needs_baud {
                return Err(KErr::Config(msg));
            }
        }
        for si in 0..self.nodes.len() {
            for (sname, dsts) in &self.nodes[si].sinks {
                if !self.nodes[si].signals_out.contains(sname) {
                    let n = &self.nodes[si].name;
                    return Err(KErr::Config(format!("signals: {n}.{}: node {n} declares no signal out {}", sname.lossy(), str_repr(sname.as_bytes()))));
                }
                for (di, dname) in dsts {
                    if !self.nodes[*di].signals_in.contains(dname) {
                        let n = &self.nodes[*di].name;
                        return Err(KErr::Config(format!("signals: {n}.{}: node {n} declares no signal in {}", dname.lossy(), str_repr(dname.as_bytes()))));
                    }
                }
            }
        }
        Ok(())
    }

    fn deliver(&mut self, dst: usize, t: i128, mut ev: Obj, t_val: Option<Value>) {
        self.in_seq += 1;
        let t64 = sat64(t);
        ev.set(Str::lit("t"), t_val.unwrap_or_else(|| int_value(t)));
        self.nodes[dst].pending.push(Pending { t: t64, seq: self.in_seq, ev: Value::Obj(ev) });
    }

    /// One output of node `ni` from the slice (t_prev, T]: record it, route it.
    fn accept(&mut self, ni: usize, ev: Value, t_prev: i64, big_t: i64) -> Result<(), KErr> {
        let (t_prev, tt) = (t_prev as i128, big_t as i128);
        let mut ev = match ev {
            Value::Obj(o) if o.contains("type") => o,
            other => {
                let s = py_str(&other);
                return Err(KErr::Node(format!("node {}: an output must be an object with a type, got {}", self.nodes[ni].name, trunc_chars(&s, 100))));
            }
        };
        let mut t = match ev.get("t") {
            None => {
                ev.set(Str::lit("t"), Value::Int(big_t));
                tt
            }
            Some(v) => match v.int_like() {
                Some(x) => x,
                None => return Err(KErr::Node(format!("node {}: output t must be an integer ns, got {}", self.nodes[ni].name, py_repr(v)))),
            },
        };
        if !(t_prev <= t && t <= tt) {
            self.nodes[ni].late_stamps += 1;
            t = t.max(t_prev).min(tt);
            ev.set(Str::lit("t"), int_value(t));
        }
        self.event(ni, &ev);
        let is_serial = ev.get("type").unwrap().is_str("serial");
        let is_frame = !is_serial && ev.get("type").unwrap().is_str("frame");
        if is_serial || is_frame {
            let port = ev.get("port").map(py_str_bytes).unwrap_or(std::borrow::Cow::Borrowed(b""));
            let node = &self.nodes[ni];
            if !node.ports.iter().any(|(k, _)| k.as_bytes() == &*port) {
                self.nodes[ni].undeclared += 1;
                return Ok(());
            }
            let Some(&(_, wi)) = node.port_wire.iter().find(|(k, _)| k.as_bytes() == &*port) else {
                return Ok(()); // a port with nothing on the other end
            };
            let wire = &self.wires[wi];
            let (dst, dst_port) = if wire.a.0 == ni && wire.a.1.as_bytes() == &*port { wire.b.clone() } else { wire.a.clone() };
            let mut arrival = t.max(tt) + wire.delay_ns;
            let name = &self.nodes[ni].name;
            // kernel.py's _hex_data: absent means empty, anything but hex is a node error
            let kind_name = if is_serial { "serial" } else { "frame" };
            let not_str = |other: &Value| KErr::Node(format!("node {name}: {kind_name} data must be a hex string, got {}", py_repr(other)));
            let not_hex = |s: &Str| {
                let head: String = String::from_utf8_lossy(s.as_bytes()).chars().take(40).collect();
                KErr::Node(format!("node {name}: {kind_name} data is not hex: {}", py_repr(&Value::Str(Str::new(&head)))))
            };
            if is_serial {
                let data = match ev.get("data") {
                    None => Str::lit(""),
                    Some(Value::Str(s)) => s.clone(),
                    Some(other) => return Err(not_str(other)),
                };
                let (norm, n) = norm_hex(data.as_bytes()).map_err(|_| not_hex(&data))?;
                let hex = match norm {
                    Some(b) => Str::O(b.into()),
                    None => data,
                };
                let wire = &mut self.wires[wi];
                bump(&mut wire.bytes, ni, n as i128);
                let mut out = Obj::with_capacity(5);
                out.0.push((Str::lit("type"), Value::str("serial")));
                out.0.push((Str::lit("port"), Value::Str(dst_port)));
                out.0.push((Str::lit("data"), Value::Str(hex)));
                if wire.pace && n > 0 {
                    let baud = match &wire.baud {
                        Some(b) => py_int(b).map_err(|e| KErr::Config(format!("wires: baud: {e}")))?,
                        None => return Err(KErr::Config(format!("wires: {}.{}: a serial wire needs a baud (or pace: false)", self.nodes[ni].name, String::from_utf8_lossy(&port)))),
                    };
                    if baud == 0 {
                        return Err(KErr::Config(format!("wires: {}.{}: a serial wire needs a baud (or pace: false)", self.nodes[ni].name, String::from_utf8_lossy(&port))));
                    }
                    let byte_ns = floor_div(10 * 1_000_000_000, baud);
                    let start = arrival.max(get_or0(&wire.line_free, ni));
                    let first = start + byte_ns;
                    let last = start + byte_ns * n as i128;
                    put(&mut wire.line_free, ni, last);
                    out.0.push((Str::lit("t_end"), int_value(last)));
                    self.deliver(dst, first, out, None);
                } else {
                    self.deliver(dst, arrival, out, None);
                }
            } else {
                let n = match ev.get("data") {
                    Some(Value::Str(s)) => norm_hex(s.as_bytes()).map_err(|_| not_hex(s))?.1,
                    _ => 0,
                };
                let wire = &mut self.wires[wi];
                bump(&mut wire.frames, ni, 1);
                bump(&mut wire.bytes, ni, n as i128);
                let mut fr = Obj::with_capacity(ev.len() + 1);
                for (k, v) in ev.0 {
                    if !matches!(k.as_bytes(), b"t" | b"node" | b"seq" | b"port") {
                        fr.0.push((k, v));
                    }
                }
                fr.0.push((Str::lit("port"), Value::Str(dst_port)));
                if let Some(rate) = wire.rate_bps.filter(|r| *r != 0) {
                    // one frame at a time per direction, in order: it starts when the wire is
                    // free and the previous frame of this direction is through, and is complete
                    // at the receiver after its bits (plus the kind's overhead) at the link rate
                    let start = (arrival - wire.delay_ns).max(get_or0(&wire.line_free, ni));
                    let end = start + floor_div((n as i128 + wire.overhead_bytes) * 8 * 1_000_000_000, rate);
                    put(&mut wire.line_free, ni, end);
                    arrival = end + wire.delay_ns;
                }
                self.deliver(dst, arrival, fr, None);
            }
        } else if ev.get("type").unwrap().is_str("signal") {
            let name = ev.get("name").map(py_str_bytes).unwrap_or(std::borrow::Cow::Borrowed(b""));
            if !self.nodes[ni].signals_out.iter().any(|s| s.as_bytes() == &*name) {
                self.nodes[ni].undeclared += 1;
                return Ok(());
            }
            let Some(sinks) = self.nodes[ni].sinks.iter().find(|(s, _)| s.as_bytes() == &*name).map(|(_, d)| d.clone()) else {
                return Ok(());
            };
            // Python's max(t, T) hands back the stamp object itself when t >= T (a bool stays a bool)
            let (at, at_val) = if t >= tt { (t, Some(ev.get("t").unwrap().clone())) } else { (tt, None) };
            let value = ev.get("value").cloned().unwrap_or(Value::Null);
            let last = sinks.len().saturating_sub(1);
            let mut value = Some(value);
            for (k, (dn, dname)) in sinks.into_iter().enumerate() {
                let v = if k == last { value.take().unwrap() } else { value.as_ref().unwrap().clone() };
                let mut out = Obj::with_capacity(4);
                out.0.push((Str::lit("type"), Value::str("signal")));
                out.0.push((Str::lit("name"), Value::Str(dname)));
                out.0.push((Str::lit("value"), v));
                self.deliver(dn, at, out, at_val.clone());
            }
        }
        Ok(())
    }

    /// One round: every node that is due is stepped to the same T (kernel.py's `step`).
    pub fn step(&mut self) -> Result<(), KErr> {
        let t0 = self.t;
        let mut big_t = t0.saturating_add(self.slice_ns);
        let min_wake = self.nodes.iter().filter_map(|n| n.wake).filter(|&w| w > t0).min();
        if self.whole {
            // a node whose wake is at or before t is due now: it keeps the next slice
            let any_wake = self.nodes.iter().filter_map(|n| n.wake).min();
            let min_pending = self.nodes.iter().filter_map(|n| n.pending.peek().map(|p| p.t)).min();
            let nxt = match (any_wake, min_pending) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            if let Some(nxt) = nxt {
                if nxt > big_t {
                    let s = self.slice_ns as i128;
                    big_t = sat64(t0 as i128 + -floor_div(-(nxt as i128 - t0 as i128), s) * s);
                }
            }
        } else if let Some(w) = min_wake {
            big_t = big_t.min(w);
        }
        if let Some(u) = self.until_ns {
            big_t = big_t.min(u);
        }
        let wall0 = Instant::now();
        let mut due = std::mem::take(&mut self.due);
        due.clear();
        for ni in 0..self.nodes.len() {
            let node = &mut self.nodes[ni];
            let has_input = node.pending.peek().is_some_and(|p| p.t <= big_t);
            if !has_input && node.wake.is_none_or(|w| w > big_t) {
                continue;
            }
            self.inputs.clear();
            while node.pending.peek().is_some_and(|p| p.t <= big_t) {
                self.inputs.push(node.pending.pop().unwrap().ev);
            }
            self.send_step(ni, big_t)?;
            due.push(ni);
        }
        for &ni in &due {
            let mut done = self.recv_done(ni)?;
            self.session_obj("in", ni, &done);
            let t_prev = self.nodes[ni].t;
            let reached = match done.get("t").and_then(|v| v.int_like()) {
                Some(r) if t_prev as i128 <= r && r <= big_t as i128 => r as i64,
                _ => {
                    let r = done.get("t").map(py_repr).unwrap_or_else(|| "None".into());
                    return Err(KErr::Node(format!("node {}: done.t is {}; the step ran from {} to {}", self.nodes[ni].name, r, t_prev, big_t)));
                }
            };
            let mut wake = self.wake_of(ni, &done)?;
            if let Some(w) = wake {
                if w < reached {
                    wake = Some(reached); // v1: a peer cannot ask to be woken before where it stands
                }
            }
            self.nodes[ni].wake = wake;
            let out = take_key(&mut done, "out");
            let outs = into_iter_py(out).ok_or_else(|| KErr::Node(format!("node {}: out must be a list", self.nodes[ni].name)))?;
            for ev in outs {
                self.accept(ni, ev, t_prev, big_t)?;
            }
            self.nodes[ni].t = reached;
            self.nodes[ni].exchanges += 1;
            if matches!(self.nodes[ni].fast, Fast::Confirming(_)) {
                if let Fast::Confirming(r) = std::mem::replace(&mut self.nodes[ni].fast, Fast::Off) {
                    self.nodes[ni].fast = Fast::On(r);
                }
            }
        }
        self.due = due;
        let dt = wall0.elapsed().as_nanos() as u64;
        self.step_wall_sum += dt as u128;
        self.step_wall_n += 1;
        self.step_wall_max = self.step_wall_max.max(dt);
        self.steps += 1;
        self.t = big_t;
        if let Some(w) = self.wall_timeout_s {
            if self.started.elapsed().as_secs_f64() > w {
                return Err(KErr::Wall(format!("wall timeout of {w:.0} s at t = {} ns", self.t)));
            }
        }
        Ok(())
    }

    /// A node's hello done asked for the fast path: make its ring (FAST_PATH.md §1.2, §3). A
    /// ring that cannot be made leaves the node on JSON (the first step does not confirm).
    fn agree_fast(&mut self, ni: usize, done: &Obj) {
        let Some(Value::Obj(f)) = done.get("fast") else { return };
        let ok = matches!(f.get("layout"), Some(Value::Int(1))) && f.get("transport").is_some_and(|t| t.is_str("shm"));
        if !ok {
            return;
        }
        let dir = std::fs::canonicalize(&self.run_dir).unwrap_or_else(|_| PathBuf::from(&self.run_dir));
        let path = dir.join(format!("{}.ring", self.nodes[ni].name));
        self.nodes[ni].port_names = self.nodes[ni].ports.iter().map(|(k, _)| k.clone()).collect();
        // COSIM_FAST_RING_BYTES: a small ring for tests of the too-long-for-the-ring fallback
        let ring_bytes = std::env::var("COSIM_FAST_RING_BYTES").ok().and_then(|v| v.parse().ok()).unwrap_or(fast::RING_BYTES);
        match Ring::create(&path, ring_bytes) {
            Ok(r) => self.nodes[ni].fast = Fast::Asked(r),
            Err(e) => eprintln!("[kernel] node {}: no fast path ({}: {e}); JSON", self.nodes[ni].name, path.display()),
        }
    }

    /// Sends node `ni` its step to `t` with self.inputs, by the path it is on, and logs it.
    fn send_step(&mut self, ni: usize, t: i64) -> Result<(), KErr> {
        let node = &mut self.nodes[ni];
        match &node.fast {
            Fast::On(_) => {
                let Node { fast, link, port_names, signals_in, codec, fast_msgs, .. } = node;
                let Fast::On(ring) = fast else { unreachable!() };
                let link = link.as_mut().unwrap();
                let fits = fast::encode_step(t, &self.inputs, port_names, signals_in, &mut self.fbuf) && self.fbuf.len() <= ring.ring_bytes;
                if fits && link.publish(ring, &self.fbuf, std::time::Duration::from_secs(1))? {
                    fast_msgs.0 += 1;
                } else {
                    fast_msgs.1 += 1;
                    // too long for the ring (or the node never took the last one): one JSON line
                    self.wbuf.clear();
                    codec.encode_step(t, &self.inputs, &mut self.wbuf);
                    link.send(&self.wbuf)?;
                }
                self.session_step(ni, t, false);
            }
            Fast::Asked(ring) => {
                // the confirmation (FAST_PATH.md §1.3), in the first step, still JSON
                let mut f = Obj::with_capacity(5);
                f.set_str("layout", Value::Int(1));
                f.set_str("shm", Value::str(&ring.path));
                f.set_str("ports", Value::Arr(node.ports.iter().map(|(k, _)| Value::Str(k.clone())).collect()));
                f.set_str("signals_in", Value::Arr(node.signals_in.iter().cloned().map(Value::Str).collect()));
                f.set_str("signals_out", Value::Arr(node.signals_out.iter().cloned().map(Value::Str).collect()));
                self.wbuf.clear();
                node.codec.encode_step(t, &self.inputs, &mut self.wbuf);
                let nl = self.wbuf.pop();
                debug_assert_eq!(nl, Some(b'\n'));
                self.wbuf.pop(); // the closing brace
                self.wbuf.extend_from_slice(b",\"fast\":");
                json::write_obj(&f, &mut self.wbuf);
                self.wbuf.extend_from_slice(b"}\n");
                node.link.as_mut().unwrap().send(&self.wbuf)?;
                if let Fast::Asked(r) = std::mem::replace(&mut node.fast, Fast::Off) {
                    node.fast = Fast::Confirming(r);
                }
                self.session_step(ni, t, false);
            }
            _ => {
                self.wbuf.clear();
                node.codec.encode_step(t, &self.inputs, &mut self.wbuf);
                node.link.as_mut().unwrap().send(&self.wbuf)?;
                self.session_step(ni, t, true);
            }
        }
        Ok(())
    }

    /// Node `ni`'s done, by the path it is on.
    fn recv_done(&mut self, ni: usize) -> Result<Obj, KErr> {
        if !matches!(self.nodes[ni].fast, Fast::On(_)) {
            return self.recv(ni, "done");
        }
        let spin = self.spin;
        let Node { fast, link, port_names, codec, name, fast_msgs, .. } = &mut self.nodes[ni];
        let Fast::On(ring) = fast else { unreachable!() };
        let link = link.as_mut().unwrap();
        let msg = match link.recv_fast(ring, "done", spin)? {
            FastIn::Ring(len) => {
                fast_msgs.0 += 1;
                ring.read_n2k(len, &mut self.fbuf);
                ring.n2k_head().store(0, std::sync::atomic::Ordering::SeqCst);
                fast::decode_from_node(&self.fbuf, port_names).map_err(|e| KErr::Node(format!("node {name}: malformed record ({e})")))?
            }
            FastIn::Line(frame) => match codec.decode(frame).inspect(|_| fast_msgs.1 += 1) {
                Ok(m) => m,
                Err(e) => {
                    let line = String::from_utf8_lossy(frame);
                    return Err(KErr::Node(format!("node {name}: malformed line ({}): {}", e, str_repr(trunc_chars(&line, 120).as_bytes()))));
                }
            },
        };
        let node = &self.nodes[ni];
        match msg {
            Value::Obj(o) if o.get("type").is_some_and(|t| t.is_str("done")) => Ok(o),
            other => {
                let s = py_str(&other);
                Err(KErr::Node(format!("node {}: expected done, got {}", node.name, trunc_chars(&s, 120))))
            }
        }
    }

    pub fn stop(&mut self, reason: &str) {
        for ni in 0..self.nodes.len() {
            if self.nodes[ni].link.is_none() {
                continue;
            }
            let mut msg = Obj::with_capacity(3);
            msg.set_str("type", Value::str("stop"));
            msg.set_str("t", Value::Int(self.t));
            msg.set_str("reason", Value::str(reason));
            let mut sent = false;
            if let Node { fast: Fast::On(ring), link: Some(link), .. } = &mut self.nodes[ni] {
                fast::encode_stop(self.t, reason, &mut self.fbuf);
                match link.publish(ring, &self.fbuf, std::time::Duration::from_millis(100)) {
                    Ok(true) => {
                        sent = true;
                        self.session_obj("out", ni, &msg);
                    }
                    Ok(false) => {}
                    Err(_) => continue,
                }
            }
            if !sent && self.send_obj(ni, &msg).is_ok() {
                self.session_obj("out", ni, &msg);
            }
        }
        if std::env::var_os("COSIM_FAST_REPORT").is_some() {
            for n in &self.nodes {
                let path = match n.fast {
                    Fast::Off => "json",
                    Fast::Asked(_) | Fast::Confirming(_) => "fast (never confirmed)",
                    Fast::On(_) => "fast",
                };
                eprintln!("[kernel] fast path: node {} {path}: {} messages on the ring, {} as JSON lines", n.name, n.fast_msgs.0, n.fast_msgs.1);
            }
        }
        for node in self.nodes.iter_mut() {
            if let Some(link) = node.link.take() {
                node.exit_code = link.close(10.0);
            }
            // the ring file is the transport's, not a result: the run directory stays as a
            // JSON run's
            if let Some(path) = node.fast.ring().map(|r| r.path.clone()) {
                node.fast = Fast::Off;
                let _ = std::fs::remove_file(path);
            }
        }
    }

    // ---- snapshots

    /// --snapshot-at: every node saves itself where it stands (its last step's end) to a file in
    /// the snapshot directory, and the kernel writes what is in flight between them (each
    /// node's undelivered inputs, its wake, the wires' state) to kernel.json.
    fn snapshot(&mut self) -> Result<(), KErr> {
        let dir = PathBuf::from(&self.snapshot_dir);
        std::fs::create_dir_all(&dir).map_err(|e| KErr::Config(format!("--snapshot-dir: {}", os_error(&e, &self.snapshot_dir))))?;
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        let files: Vec<String> = self.nodes.iter().map(|n| format!("{}.snap", n.name)).collect();
        for ni in 0..self.nodes.len() {
            let mut msg = Obj::with_capacity(3);
            msg.set_str("type", Value::str("snapshot"));
            msg.set_str("t", Value::Int(self.nodes[ni].t));
            msg.set_str("path", Value::str(&dir.join(&files[ni]).display().to_string()));
            // a JSON line on every path (a node on the fast path takes one where it waits for a record)
            self.send_obj(ni, &msg)?;
            self.session_obj("out", ni, &msg);
        }
        let mut errors = Vec::new();
        for ni in 0..self.nodes.len() {
            let done = self.recv_done(ni)?;
            self.session_obj("in", ni, &done);
            if let Some(e) = done.get("error") {
                errors.push(format!("{}: {}", self.nodes[ni].name, py_str(e)));
            } else if done.get("saved").is_none() {
                errors.push(format!("{}: answered without saved", self.nodes[ni].name));
            }
        }
        if !errors.is_empty() {
            return Err(KErr::Node(format!("snapshot at t = {} ns: {}", self.t, errors.join("; "))));
        }
        let i = |x: i128| int_value(x);
        let pairs = |v: &[(usize, i128)], nodes: &[Node]| Value::Arr(v.iter().map(|(n, x)| Value::Arr(vec![Value::str(&nodes[*n].name), i(*x)])).collect());
        let mut nodes = Vec::new();
        for (ni, n) in self.nodes.iter().enumerate() {
            let mut pend: Vec<&Pending> = n.pending.iter().collect();
            pend.sort_by_key(|p| (p.t, p.seq));
            let mut o = Obj::new();
            o.set_str("name", Value::str(&n.name));
            o.set_str("file", Value::str(&files[ni]));
            o.set_str("t", Value::Int(n.t));
            o.set_str("wake", n.wake.map_or(Value::Null, Value::Int));
            o.set_str("exchanges", i(n.exchanges as i128));
            o.set_str("late_stamps", i(n.late_stamps as i128));
            o.set_str("undeclared", i(n.undeclared as i128));
            o.set_str("pending", Value::Arr(pend.iter().map(|p| Value::Arr(vec![Value::Int(p.t), i(p.seq as i128), p.ev.clone()])).collect()));
            nodes.push(Value::Obj(o));
        }
        let wires: Vec<Value> = self.wires.iter().map(|w| {
            let mut o = Obj::new();
            o.set_str("line_free", pairs(&w.line_free, &self.nodes));
            o.set_str("bytes", pairs(&w.bytes, &self.nodes));
            o.set_str("frames", pairs(&w.frames, &self.nodes));
            Value::Obj(o)
        }).collect();
        let mut st = Obj::new();
        st.set_str("format", Value::str(SNAPSHOT_FORMAT));
        st.set_str("name", self.topo.get("name").cloned().unwrap_or(Value::Null));
        st.set_str("t", Value::Int(self.t));
        st.set_str("slice_ns", Value::Int(self.slice_ns));
        st.set_str("rounds", Value::str(if self.whole { "whole" } else { "wake" }));
        st.set_str("seq", i(self.seq as i128));
        st.set_str("in_seq", i(self.in_seq as i128));
        st.set_str("steps", i(self.steps as i128));
        st.set_str("nodes", Value::Arr(nodes));
        st.set_str("wires", Value::Arr(wires));
        let mut b = Vec::new();
        json::write_obj(&st, &mut b);
        b.push(b'\n');
        let path = dir.join(SNAPSHOT_FILE);
        std::fs::write(&path, &b).map_err(|e| KErr::Config(format!("--snapshot-dir: {}", os_error(&e, &path.display().to_string()))))?;
        eprintln!("[kernel] snapshot at {:.3} s -> {}", self.t as f64 / 1e9, dir.display());
        Ok(())
    }

    /// --restore, after the hello: the kernel's side of the snapshot (time, counters, what was
    /// in flight, each node's wake as it was: the hello's is a restarted node's guess).
    fn restore_state(&mut self) -> Result<(), KErr> {
        let Some((st, _)) = self.restore.take() else { return Ok(()) };
        let bad = |what: &str| KErr::Config(format!("--restore: {SNAPSHOT_FILE}: bad {what}"));
        let int = |o: &Obj, k: &str| o.get(k).and_then(|v| v.int_like()).ok_or_else(|| bad(k));
        self.t = sat64(int(&st, "t")?);
        // seq went on from the snapshot's last in new(), so the hello's mote_added events and
        // everything after are numbered without a gap
        self.in_seq = int(&st, "in_seq")? as u64;
        self.steps = int(&st, "steps")? as u64;
        let names: Vec<String> = self.nodes.iter().map(|n| n.name.clone()).collect();
        let node_of = |v: &Value| -> Result<usize, KErr> {
            let n = py_str(v);
            names.iter().position(|x| *x == n).ok_or_else(|| bad("node name"))
        };
        for (ni, n) in st.get("nodes").and_then(|v| v.py_iter()).unwrap_or_default().iter().enumerate() {
            let o = n.as_obj().ok_or_else(|| bad("node"))?;
            let node = &mut self.nodes[ni];
            node.t = sat64(int(o, "t")?);
            node.wake = o.get("wake").and_then(|v| v.int_like()).map(sat64);
            node.exchanges = int(o, "exchanges")? as u64;
            node.late_stamps = int(o, "late_stamps")? as u64;
            node.undeclared = int(o, "undeclared")? as u64;
            node.pending.clear();
            for p in o.get("pending").and_then(|v| v.py_iter()).unwrap_or_default() {
                let Value::Arr(p) = p else { return Err(bad("pending")) };
                let [t, seq, ev] = <[Value; 3]>::try_from(p).map_err(|_| bad("pending"))?;
                node.pending.push(Pending { t: t.int_like().map(sat64).ok_or_else(|| bad("pending"))?, seq: seq.int_like().ok_or_else(|| bad("pending"))? as u64, ev });
            }
        }
        let wires = st.get("wires").and_then(|v| v.py_iter()).unwrap_or_default();
        if wires.len() != self.wires.len() {
            return Err(bad("wires (another topology?)"));
        }
        for (wi, w) in wires.iter().enumerate() {
            let o = w.as_obj().ok_or_else(|| bad("wire"))?;
            let mut lists: [Vec<(usize, i128)>; 3] = Default::default();
            for (k, key) in ["line_free", "bytes", "frames"].into_iter().enumerate() {
                for e in o.get(key).and_then(|v| v.py_iter()).unwrap_or_default() {
                    let Value::Arr(e) = e else { return Err(bad(key)) };
                    if e.len() != 2 {
                        return Err(bad(key));
                    }
                    lists[k].push((node_of(&e[0])?, e[1].int_like().ok_or_else(|| bad(key))?));
                }
            }
            let [line_free, bytes, frames] = lists;
            let wire = &mut self.wires[wi];
            (wire.line_free, wire.bytes, wire.frames) = (line_free, bytes, frames);
        }
        eprintln!("[kernel] restored the run at {:.3} s", self.t as f64 / 1e9);
        Ok(())
    }

    // ---- the run

    /// Returns (verdict, termination_reason, exit_code).
    pub fn run(&mut self) -> (String, String, i32) {
        let _ = std::fs::create_dir_all(&self.run_dir);
        let rd = PathBuf::from(&self.run_dir);
        self.events = File::create(rd.join("events.ndjson")).ok().map(|f| BufWriter::with_capacity(1 << 18, f));
        self.session = if self.record_session { File::create(rd.join("session.ndjson")).ok().map(|f| BufWriter::with_capacity(1 << 18, f)) } else { None };
        let mut reason = "completed".to_string();
        let mut verdict = "pass".to_string();
        let mut code = 0;
        let mut error: Option<String> = None;
        let res = (|| -> Result<(), KErr> {
            self.hello()?;
            while self.until_ns.is_none_or(|u| self.t < u) {
                self.step()?;
                if self.snapshot_at.is_some_and(|at| self.t >= at) {
                    self.snapshot_at = None;
                    self.snapshot()?;
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.stop("completed");
                let bad: Vec<String> = self.nodes.iter().filter(|n| !matches!(n.exit_code, None | Some(0))).map(|n| format!("{}: {}", n.name, n.exit_code.unwrap())).collect();
                if !bad.is_empty() {
                    verdict = "fail".into();
                    reason = "simulator_error".into();
                    code = 4;
                    error = Some(format!("nodes exited with {}", bad.join(", ")));
                } else if let Some(d) = &self.divergence {
                    verdict = "fail".into();
                    reason = "assertion_failed".into();
                    code = 1;
                    error = Some(format!("session diverges from {}: {d}", self.compare_path.as_deref().unwrap_or("")));
                }
            }
            Err(e) => {
                code = e.code();
                error = Some(e.msg().to_string());
                verdict = if code == 4 { "fail" } else { "inconclusive" }.into();
                reason = match code {
                    2 => "invalid_config",
                    4 => "simulator_error",
                    _ => "timeout_wall",
                }
                .into();
                self.stop(&reason);
            }
        }
        if let Some(mut f) = self.events.take() {
            let _ = f.flush();
        }
        if let Some(mut f) = self.session.take() {
            let _ = f.flush();
        }
        self.compare = None;
        if let Some(e) = &error {
            eprintln!("[kernel] {reason}: {e}");
        }
        self.write_run_dir(&verdict, &reason, code, error.as_deref());
        (verdict, reason, code)
    }

    // ---- the run directory

    fn write_run_dir(&mut self, verdict: &str, reason: &str, code: i32, error: Option<&str>) {
        let version = util::git_version(&self.repo);
        let wall_ms = (self.started.elapsed().as_secs_f64() * 1000.0 * 10.0).round_ties_even() / 10.0;
        let s = |x: &str| Value::str(x);
        let obj = |pairs: Vec<(&'static str, Value)>| {
            let mut o = Obj::with_capacity(pairs.len());
            for (k, v) in pairs {
                o.0.push((Str::lit(k), v));
            }
            Value::Obj(o)
        };
        let mut firmware = Vec::new();
        for node in &self.nodes {
            let fws = node.spec.get("firmware").and_then(|v| v.py_iter()).unwrap_or_default();
            for fw in fws {
                let fws = py_str(&fw);
                let mut p = PathBuf::from(&fws);
                if !p.is_absolute() && !p.exists() {
                    p = self.repo.join(&fws);
                }
                let sha = if p.exists() { util::sha256_of(&p).map(|h| Value::str(&h)).unwrap_or(Value::Null) } else { Value::Null };
                firmware.push(obj(vec![("path", s(&fws)), ("node", Value::Int(node.index as i64)), ("type", s("input")), ("sha256", sha)]));
            }
        }
        let deterministic = self.nodes.iter().all(|n| n.deterministic);
        let exchanges = {
            let mut o = Obj::new();
            for n in &self.nodes {
                o.set(Str::new(&n.name), Value::Int(n.exchanges as i64));
            }
            Value::Obj(o)
        };
        let (mean, max) = if self.step_wall_n > 0 {
            (Value::Int((self.step_wall_sum as f64 / self.step_wall_n as f64) as i64), Value::Int(self.step_wall_max as i64))
        } else {
            (Value::Null, Value::Null)
        };
        let mut metrics = Obj::new();
        metrics.0.push((Str::lit("steps"), obj(vec![("unit", s("count")), ("value", Value::Int(self.steps as i64)), ("definition", s("lock-step rounds: every due node stepped to the same T per round"))])));
        metrics.0.push((Str::lit("exchanges"), obj(vec![("unit", s("count")), ("value", exchanges), ("definition", s("step/done exchanges per node; a node with wake null and no input is not stepped"))])));
        metrics.0.push((
            Str::lit("wall_per_step"),
            obj(vec![("unit", s("ns")), ("definition", s("wall time from the first step message sent to the last done received, per round")), ("value", obj(vec![("mean", mean), ("max", max)]))]),
        ));
        metrics.0.push((
            Str::lit("late_stamps"),
            obj(vec![("unit", s("count")), ("value", Value::Int(self.nodes.iter().map(|n| n.late_stamps as i64).sum())), ("definition", s("outputs stamped outside the slice that produced them, clamped into it"))]),
        ));
        metrics.0.push((
            Str::lit("undeclared"),
            obj(vec![
                ("unit", s("count")),
                ("value", Value::Int(self.nodes.iter().map(|n| n.undeclared as i64).sum())),
                ("definition", s("serial, frame or signal outputs on a port or name the node did not declare in hello; recorded, not routed")),
            ]),
        ));
        let mut wires = Obj::new();
        for w in &self.wires {
            let key = format!("{}.{}<->{}.{}", self.nodes[w.a.0].name, w.a.1.lossy(), self.nodes[w.b.0].name, w.b.1.lossy());
            let per = |v: &[(usize, i128)]| {
                let mut o = Obj::new();
                for (n, c) in v {
                    o.set(Str::new(&self.nodes[*n].name), int_value(*c));
                }
                Value::Obj(o)
            };
            wires.set(Str::new(&key), obj(vec![("kind", Value::Str(w.kind.clone())), ("bytes", per(&w.bytes)), ("frames", per(&w.frames))]));
        }
        if !wires.is_empty() {
            metrics.0.push((Str::lit("wires"), obj(vec![("unit", s("count")), ("value", Value::Obj(wires)), ("definition", s("per wire, bytes and frames (can, eth) carried per source node"))])));
        }
        let mut artifacts = vec![("events", s("events.ndjson")), ("config", s("config.effective.yaml")), ("replay", s("scenario.replay.yaml"))];
        if self.record_session {
            artifacts.push(("session", s("session.ndjson")));
        }
        let seed = self.topo.get("seed").unwrap().clone();
        let mut result = match obj(vec![
            ("protocol", s(PROTOCOL)),
            ("simulator", s(SIMULATOR)),
            ("version", s(&version)),
            ("run_dir", s(&self.run_dir)),
            ("verdict", s(verdict)),
            ("termination_reason", s(reason)),
            ("exit_code", Value::Int(code as i64)),
            ("seed", seed.clone()),
            ("deterministic", Value::Bool(deterministic)),
            ("simulation_time_ns", Value::Int(self.t)),
            ("wall_ms", Value::Float(wall_ms)),
            ("nodes", Value::Int(self.nodes.len() as i64)),
            ("firmware", Value::Arr(firmware.clone())),
            ("conditions", Value::Arr(vec![])),
            ("metrics", Value::Obj(metrics.clone())),
            ("artifacts", obj(artifacts)),
        ]) {
            Value::Obj(o) => o,
            _ => unreachable!(),
        };
        if let Some(e) = error {
            result.0.push((Str::lit("error"), s(e)));
        }
        if self.compare_set || self.divergence.is_some() {
            result.0.push((
                Str::lit("session_compare"),
                obj(vec![("identical", Value::Bool(self.divergence.is_none())), ("first_divergence", self.divergence.as_deref().map(s).unwrap_or(Value::Null))]),
            ));
        }
        let rd = PathBuf::from(&self.run_dir);
        write_json_file(&rd.join("result.json"), &Value::Obj(result), "");

        let mut nodes_decl = Obj::new();
        for n in &self.nodes {
            let mut ports = Obj::new();
            for (k, v) in &n.ports {
                ports.0.push((k.clone(), Value::Str(v.clone())));
            }
            let sorted = |v: &[Str]| {
                let mut v: Vec<Str> = v.to_vec();
                v.sort();
                Value::Arr(v.into_iter().map(Value::Str).collect())
            };
            nodes_decl.set(
                Str::new(&n.index.to_string()),
                obj(vec![
                    ("name", s(&n.name)),
                    ("ports", Value::Obj(ports)),
                    ("signals", obj(vec![("in", sorted(&n.signals_in)), ("out", sorted(&n.signals_out))])),
                    ("deterministic", Value::Bool(n.deterministic)),
                ]),
            );
        }
        let mut obs = self.observations.clone();
        obs.sort_by(|a, b| match (a, b) {
            (Value::Str(x), Value::Str(y)) => x.cmp(y),
            _ => json::to_vec(a).cmp(&json::to_vec(b)),
        });
        let mut cap_metrics = Obj::new();
        for (k, v) in &metrics.0 {
            let v = v.as_obj().unwrap();
            cap_metrics.0.push((k.clone(), obj(vec![("unit", v.get("unit").unwrap().clone()), ("definition", v.get("definition").unwrap().clone())])));
        }
        let mut notes: Vec<Value> = self.nodes.iter().map(|n| s(&format!("node {} is {}", n.index, str_repr(n.name.as_bytes())))).collect();
        notes.push(s("an output known at the end of slice k is delivered in slice k+1 at max(arrival, T_k): every wire carries up to one slice of delay"));
        let derivation = format!(
            "the kernel owns the clock; every node runs to the kernel's T and nothing else moves it; seed from the topology is handed to every node in hello{}",
            if deterministic { "" } else { "; a node declared itself non-deterministic in hello" }
        );
        let caps = obj(vec![
            ("protocol", s(PROTOCOL)),
            ("simulator", s(SIMULATOR)),
            ("version", s(&version)),
            ("targets", Value::Arr(vec![s(&py_str(self.topo.get("name").unwrap()))])),
            ("operations", Value::Arr(vec![s("capabilities")])),
            ("actions", Value::Obj(Obj::new())),
            ("observations", Value::Arr(obs)),
            ("conditions", Value::Arr(vec![])),
            ("metrics", Value::Obj(cap_metrics)),
            ("determinism", obj(vec![("deterministic", Value::Bool(deterministic)), ("seedable", Value::Bool(true)), ("breaks_with", Value::Arr(vec![])), ("derivation", s(&derivation))])),
            (
                "limitations",
                obj(vec![
                    ("stubs", Value::Arr(vec![])),
                    ("unmodelled", Value::Arr(vec![s("wires are point to point and lossless: bytes at 10 bits per byte at the wire's baud, frames whole, in order, serialised at rate_bps when given, after delay_us; no errors, no arbitration, no collisions")])),
                    ("notes", Value::Arr(notes)),
                ]),
            ),
            ("nodes", Value::Obj(nodes_decl)),
        ]);
        write_json_file(&rd.join("capabilities.json"), &caps, "");

        let mut eff = Obj::new();
        eff.0.push((Str::lit("protocol"), s(PROTOCOL)));
        eff.0.push((Str::lit("simulator"), s(SIMULATOR)));
        eff.0.push((Str::lit("version"), s(&version)));
        eff.0.push((Str::lit("name"), self.topo.get("name").unwrap().clone()));
        eff.0.push((Str::lit("slice_us"), self.topo.get("slice_us").unwrap().clone()));
        if self.whole {
            eff.0.push((Str::lit("rounds"), s("whole")));
        }
        eff.0.push((Str::lit("seed"), seed.clone()));
        eff.0.push((Str::lit("until_ms"), self.until_ns.map(|u| int_value(floor_div(u as i128, 1_000_000))).unwrap_or(Value::Null)));
        if let Some(r) = &self.restore_arg {
            eff.0.push((Str::lit("restore"), s(r)));
        }
        let mut enodes = Obj::new();
        for n in &self.nodes {
            let mut o = Obj::with_capacity(n.spec.len() + 1);
            o.0.push((Str::lit("node"), Value::Int(n.index as i64)));
            for (k, v) in &n.spec.0 {
                o.set(k.clone(), v.clone());
            }
            enodes.set(Str::new(&n.name), Value::Obj(o));
        }
        eff.0.push((Str::lit("nodes"), Value::Obj(enodes)));
        let or_empty = |k: &str| match self.topo.get(k) {
            Some(v) if v.truthy() => v.clone(),
            _ => Value::Arr(vec![]),
        };
        eff.0.push((Str::lit("wires"), or_empty("wires")));
        eff.0.push((Str::lit("signals"), or_empty("signals")));
        let effective = Value::Obj(eff);
        let _ = std::fs::write(rd.join("config.effective.yaml"), yaml::dump(&effective));
        let replay = obj(vec![
            ("protocol", s(PROTOCOL)),
            ("simulator", s(SIMULATOR)),
            ("version", s(&version)),
            ("seed", seed),
            ("firmware", Value::Arr(firmware)),
            ("config", effective),
            ("expect", Value::Arr(vec![])),
            ("actions", Value::Arr(vec![])),
        ]);
        write_json_file(&rd.join("scenario.replay.yaml"), &replay, "# what to run again: tools/cosim/kernel.py with this config (JSON, which is YAML)\n");
    }
}

fn take_key(o: &mut Obj, k: &str) -> Option<Value> {
    o.0.iter_mut().find(|(key, _)| key.eq_str(k)).map(|(_, v)| std::mem::replace(v, Value::Null))
}

fn write_json_file(path: &Path, v: &Value, header: &str) {
    let mut out = header.as_bytes().to_vec();
    json::write_indent(v, 0, &mut out);
    out.push(b'\n');
    let _ = std::fs::write(path, out);
}
