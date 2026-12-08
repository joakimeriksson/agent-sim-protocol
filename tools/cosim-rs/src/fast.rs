//! The lock-step fast path of tools/cosim/FAST_PATH.md: the shared-memory ring file (§3) and
//! the layout-1 records (§2), encoded from and decoded to the same JSON values the JSON path
//! carries, so routing and logging do not know which path a node took.

use crate::json;
use crate::value::{int_value, Obj, Str, Value};
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64};

pub const MAGIC: &[u8; 8] = b"csimring";
pub const HEADER: usize = 256;
pub const RING_BYTES: u32 = 4 << 20;
pub const NONE: u64 = u64::MAX;

pub const K_STEP: u16 = 1;
pub const K_DONE: u16 = 2;
pub const K_FRAME: u16 = 3;
pub const K_SIGNAL: u16 = 4;
pub const K_SERIAL: u16 = 5;
pub const K_STOP: u16 = 6;
pub const K_JSON: u16 = 7;

/// One node's ring file, mapped.
pub struct Ring {
    map: memmap2::MmapMut,
    pub ring_bytes: usize,
    pub path: String,
}

impl Ring {
    pub fn create(path: &Path, ring_bytes: u32) -> std::io::Result<Ring> {
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        f.set_len((HEADER + 2 * ring_bytes as usize) as u64)?;
        let mut map = unsafe { memmap2::MmapMut::map_mut(&f)? };
        map[0..8].copy_from_slice(MAGIC);
        map[8..12].copy_from_slice(&1u32.to_le_bytes());
        map[12..16].copy_from_slice(&ring_bytes.to_le_bytes());
        Ok(Ring { map, ring_bytes: ring_bytes as usize, path: path.to_string_lossy().into_owned() })
    }

    fn a64(&self, off: usize) -> &AtomicU64 {
        unsafe { &*(self.map.as_ptr().add(off) as *const AtomicU64) }
    }
    /// kernel -> node head
    pub fn k2n_head(&self) -> &AtomicU64 {
        self.a64(64)
    }
    /// node -> kernel head
    pub fn n2k_head(&self) -> &AtomicU64 {
        self.a64(128)
    }
    /// sleeping[0]: the kernel waits; sleeping[1]: the node waits
    pub fn sleeping(&self, who: usize) -> &AtomicU32 {
        unsafe { &*(self.map.as_ptr().add(192 + 4 * who) as *const AtomicU32) }
    }
    /// Copies a message into the kernel -> node ring (the caller publishes the head).
    pub fn write_k2n(&self, msg: &[u8]) {
        assert!(msg.len() <= self.ring_bytes);
        unsafe { std::ptr::copy_nonoverlapping(msg.as_ptr(), self.map.as_ptr().add(HEADER) as *mut u8, msg.len()) }
    }
    /// Copies the node -> kernel message of `len` bytes out.
    pub fn read_n2k(&self, len: usize, out: &mut Vec<u8>) {
        let len = len.min(self.ring_bytes);
        out.clear();
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(self.map.as_ptr().add(HEADER + self.ring_bytes), len) });
    }
}

// ----------------------------------------------------------------------------- encoding

fn begin(out: &mut Vec<u8>, kind: u16, n: u16) -> usize {
    let at = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    at
}

fn end(out: &mut Vec<u8>, at: usize) {
    let len = (out.len() - at) as u32;
    out[at..at + 4].copy_from_slice(&len.to_le_bytes());
    while !out.len().is_multiple_of(8) {
        out.push(0);
    }
}

fn u64_of(v: Option<&Value>) -> Option<u64> {
    match v {
        Some(Value::Int(i)) if *i >= 0 => Some(*i as u64),
        Some(Value::UInt(u)) if *u != NONE => Some(*u),
        _ => None,
    }
}

/// Lowercase even-length hex -> bytes (anything else: None, so the item goes as JSON and the
/// node sees exactly the string the JSON path would give it).
fn hex_bytes(v: Option<&Value>) -> Option<Vec<u8>> {
    let s = v?.as_str_bytes_opt()?;
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let d = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    s.chunks(2).map(|p| Some(d(p[0])? << 4 | d(p[1])?)).collect()
}

fn index_of(list: &[Str], v: Option<&Value>) -> Option<u16> {
    let s = v?.as_str_bytes_opt()?;
    list.iter().position(|x| x.as_bytes() == s).and_then(|i| u16::try_from(i).ok())
}

fn keys_within(o: &Obj, allowed: &[&str]) -> bool {
    o.0.iter().all(|(k, _)| allowed.iter().any(|a| k.as_bytes() == a.as_bytes()))
}

/// One step input as a fixed record when it carries exactly what the record can, else None.
fn encode_input(ev: &Value, ports: &[Str], signals_in: &[Str], out: &mut Vec<u8>) -> bool {
    let Value::Obj(o) = ev else { return false };
    let Some(ty) = o.get("type") else { return false };
    if ty.is_str("frame") {
        if !keys_within(o, &["type", "kind", "can_id", "ext", "rtr", "fd", "brs", "data", "port", "t"]) {
            return false;
        }
        let (Some(t), Some(port), Some(data)) = (u64_of(o.get("t")), index_of(ports, o.get("port")), hex_bytes(o.get("data"))) else { return false };
        let (kind, id, mut flags) = match o.get("kind") {
            Some(k) if k.is_str("can") => match o.get("can_id") {
                Some(Value::Int(i)) if (0..=u32::MAX as i64).contains(i) => (0u8, *i as u32, 0u8),
                _ => return false,
            },
            Some(k) if k.is_str("eth") => {
                if o.contains("can_id") {
                    return false;
                }
                (1u8, 0u32, 0u8)
            }
            _ => return false,
        };
        for (bit, name) in [(1u8, "ext"), (2, "rtr"), (4, "fd"), (8, "brs")] {
            match o.get(name) {
                None => {}
                Some(Value::Bool(true)) if kind == 0 => flags |= bit,
                _ => return false,
            }
        }
        let at = begin(out, K_FRAME, 0);
        out.extend_from_slice(&t.to_le_bytes());
        out.extend_from_slice(&port.to_le_bytes());
        out.push(flags);
        out.push(kind);
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        end(out, at);
        true
    } else if ty.is_str("signal") {
        if !keys_within(o, &["type", "name", "value", "t"]) {
            return false;
        }
        let (Some(t), Some(name)) = (u64_of(o.get("t")), index_of(signals_in, o.get("name"))) else { return false };
        // numbers a JSON parser gives as floats; an int would come back as a float, so not here
        let Some(Value::Arr(vals)) = o.get("value") else { return false };
        if !vals.iter().all(|v| matches!(v, Value::Float(_))) {
            return false;
        }
        let at = begin(out, K_SIGNAL, 0);
        out.extend_from_slice(&t.to_le_bytes());
        out.extend_from_slice(&name.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(vals.len() as u32).to_le_bytes());
        for v in vals {
            if let Value::Float(f) = v {
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
        end(out, at);
        true
    } else if ty.is_str("serial") {
        if !keys_within(o, &["type", "port", "data", "t_end", "t"]) {
            return false;
        }
        let (Some(t), Some(port), Some(data)) = (u64_of(o.get("t")), index_of(ports, o.get("port")), hex_bytes(o.get("data"))) else { return false };
        let t_end = match o.get("t_end") {
            None => NONE,
            v => match u64_of(v) {
                Some(x) => x,
                None => return false,
            },
        };
        let at = begin(out, K_SERIAL, 0);
        out.extend_from_slice(&t.to_le_bytes());
        out.extend_from_slice(&t_end.to_le_bytes());
        out.extend_from_slice(&port.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        end(out, at);
        true
    } else {
        false
    }
}

fn json_record(v: &Value, out: &mut Vec<u8>) {
    let at = begin(out, K_JSON, 0);
    json::write(v, out);
    end(out, at);
}

/// A step as layout-1 records into `out` (cleared first). False when it cannot be one message
/// of layout 1 (more inputs than a u16 counts): the caller sends JSON.
pub fn encode_step(t: i64, inputs: &[Value], ports: &[Str], signals_in: &[Str], out: &mut Vec<u8>) -> bool {
    out.clear();
    let (Ok(n), true) = (u16::try_from(inputs.len()), t >= 0) else { return false };
    let at = begin(out, K_STEP, n);
    out.extend_from_slice(&(t as u64).to_le_bytes());
    end(out, at);
    for ev in inputs {
        let mark = out.len();
        if !encode_input(ev, ports, signals_in, out) {
            out.truncate(mark);
            json_record(ev, out);
        }
    }
    true
}

pub fn encode_stop(t: i64, reason: &str, out: &mut Vec<u8>) {
    out.clear();
    let at = begin(out, K_STOP, 0);
    out.extend_from_slice(&(t.max(0) as u64).to_le_bytes());
    json::write_str(reason.as_bytes(), out);
    end(out, at);
}

// ----------------------------------------------------------------------------- decoding

fn rd16(b: &[u8], o: usize) -> Result<u16, String> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| "record cut short".into())
}
fn rd32(b: &[u8], o: usize) -> Result<u32, String> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| "record cut short".into())
}
fn rd64(b: &[u8], o: usize) -> Result<u64, String> {
    b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| "record cut short".into())
}

fn hex_str(b: &[u8]) -> Str {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = Vec::with_capacity(2 * b.len());
    for &x in b {
        s.push(H[(x >> 4) as usize]);
        s.push(H[(x & 15) as usize]);
    }
    Str::O(s.into())
}

fn parse_json(text: &[u8]) -> Result<Value, String> {
    std::str::from_utf8(text).map_err(|e| e.to_string())?;
    json::parse(text).map_err(|e| e.describe(text))
}

/// (header len, kind, n) of the record at `o`, checked against the message.
fn header(b: &[u8], o: usize) -> Result<(usize, u16, u16), String> {
    let len = rd32(b, o)? as usize;
    let kind = rd16(b, o + 4)?;
    let n = rd16(b, o + 6)?;
    if len < 8 || o + len > b.len() {
        return Err(format!("record at byte {o}: length {len} outside the message of {} bytes", b.len()));
    }
    Ok((len, kind, n))
}

fn pad8(x: usize) -> usize {
    (x + 7) & !7
}

/// A node's message from its ring: a done record (its outputs: kind 3 frames, kind 7 JSON) as
/// the canonical JSON done of FAST_PATH.md §2, or a kind-7 message as its JSON.
pub fn decode_from_node(b: &[u8], ports: &[Str]) -> Result<Value, String> {
    let (len, kind, n) = header(b, 0)?;
    match kind {
        K_JSON => parse_json(&b[8..len]),
        K_DONE => {
            if len < 24 {
                return Err("done record shorter than 24 bytes".into());
            }
            let t = rd64(b, 8)?;
            let wake = rd64(b, 16)?;
            let mut out = Vec::with_capacity(n as usize);
            let mut o = pad8(len);
            for _ in 0..n {
                let (ilen, ik, _) = header(b, o)?;
                out.push(match ik {
                    K_FRAME => decode_frame(&b[o..o + ilen], ports)?,
                    K_JSON => parse_json(&b[o + 8..o + ilen])?,
                    k => return Err(format!("a node's output is a frame (kind 3) or JSON (kind 7), not kind {k}")),
                });
                o += pad8(ilen);
            }
            let mut d = Obj::with_capacity(4);
            d.0.push((Str::lit("type"), Value::str("done")));
            d.0.push((Str::lit("t"), int_value(t as i128)));
            d.0.push((Str::lit("wake"), if wake == NONE { Value::Null } else { int_value(wake as i128) }));
            d.0.push((Str::lit("out"), Value::Arr(out)));
            Ok(Value::Obj(d))
        }
        k => Err(format!("expected a done (kind 2) or JSON (kind 7) record, got kind {k}")),
    }
}

fn decode_frame(r: &[u8], ports: &[Str]) -> Result<Value, String> {
    let t = rd64(r, 8)?;
    let port = rd16(r, 16)? as usize;
    let flags = *r.get(18).ok_or("record cut short")?;
    let kind = *r.get(19).ok_or("record cut short")?;
    let id = rd32(r, 20)?;
    let dlen = rd32(r, 24)? as usize;
    let data = r.get(28..28 + dlen).ok_or("frame data runs past its record")?;
    let pname = ports.get(port).ok_or_else(|| format!("frame port {port}: the node declared {} ports", ports.len()))?;
    let mut f = Obj::with_capacity(9);
    f.0.push((Str::lit("type"), Value::str("frame")));
    f.0.push((Str::lit("t"), int_value(t as i128)));
    f.0.push((Str::lit("port"), Value::Str(pname.clone())));
    match kind {
        0 => {
            f.0.push((Str::lit("kind"), Value::str("can")));
            f.0.push((Str::lit("can_id"), Value::Int(id as i64)));
            for (bit, name) in [(1u8, "ext"), (2, "rtr"), (4, "fd"), (8, "brs")] {
                if flags & bit != 0 {
                    f.0.push((Str::lit(name), Value::Bool(true)));
                }
            }
        }
        1 => {
            if flags != 0 {
                return Err("an eth frame record has no flags".into());
            }
            f.0.push((Str::lit("kind"), Value::str("eth")));
        }
        k => return Err(format!("frame kind byte {k} (0 can, 1 eth)")),
    }
    f.0.push((Str::lit("data"), Value::Str(hex_str(data))));
    Ok(Value::Obj(f))
}

/// Decodes a kernel message (for tests and for nodes written in Rust): a step's t and inputs as
/// the JSON values they stand for, or a stop's (t, reason).
pub enum KernelMsg {
    Step(u64, Vec<Value>),
    Stop(u64, Value),
    Json(Value),
}

pub fn decode_from_kernel(b: &[u8], ports: &[Str], signals_in: &[Str]) -> Result<KernelMsg, String> {
    let (len, kind, n) = header(b, 0)?;
    match kind {
        K_JSON => Ok(KernelMsg::Json(parse_json(&b[8..len])?)),
        K_STOP => Ok(KernelMsg::Stop(rd64(b, 8)?, parse_json(&b[16..len])?)),
        K_STEP => {
            let t = rd64(b, 8)?;
            let mut ins = Vec::new();
            let mut o = pad8(len);
            for _ in 0..n {
                let (ilen, ik, _) = header(b, o)?;
                let r = &b[o..o + ilen];
                let mut e = Obj::new();
                match ik {
                    K_FRAME => {
                        if let Value::Obj(f) = decode_frame(r, ports)? {
                            for (k, v) in f.0 {
                                if k.as_bytes() != b"t" && k.as_bytes() != b"port" {
                                    e.0.push((k, v));
                                }
                            }
                            e.0.push((Str::lit("port"), Value::Str(ports[rd16(r, 16)? as usize].clone())));
                            e.0.push((Str::lit("t"), int_value(rd64(r, 8)? as i128)));
                        }
                    }
                    K_SIGNAL => {
                        let name = signals_in.get(rd16(r, 16)? as usize).ok_or("signal index")?.clone();
                        let cnt = rd32(r, 20)? as usize;
                        let vals = (0..cnt).map(|i| rd64(r, 24 + 8 * i).map(|x| Value::Float(f64::from_bits(x)))).collect::<Result<Vec<_>, _>>()?;
                        e.0.push((Str::lit("type"), Value::str("signal")));
                        e.0.push((Str::lit("name"), Value::Str(name)));
                        e.0.push((Str::lit("value"), Value::Arr(vals)));
                        e.0.push((Str::lit("t"), int_value(rd64(r, 8)? as i128)));
                    }
                    K_SERIAL => {
                        let t_end = rd64(r, 16)?;
                        let port = ports.get(rd16(r, 24)? as usize).ok_or("serial port index")?.clone();
                        let dlen = rd32(r, 28)? as usize;
                        e.0.push((Str::lit("type"), Value::str("serial")));
                        e.0.push((Str::lit("port"), Value::Str(port)));
                        e.0.push((Str::lit("data"), Value::Str(hex_str(r.get(32..32 + dlen).ok_or("serial data")?))));
                        if t_end != NONE {
                            e.0.push((Str::lit("t_end"), int_value(t_end as i128)));
                        }
                        e.0.push((Str::lit("t"), int_value(rd64(r, 8)? as i128)));
                    }
                    K_JSON => {
                        ins.push(parse_json(&r[8..])?);
                        o += pad8(ilen);
                        continue;
                    }
                    k => return Err(format!("step input of kind {k}")),
                }
                ins.push(Value::Obj(e));
                o += pad8(ilen);
            }
            Ok(KernelMsg::Step(t, ins))
        }
        k => Err(format!("kernel message of kind {k}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Value {
        json::parse(s.as_bytes()).unwrap()
    }

    #[test]
    fn step_inputs_round_trip_as_the_json_the_kernel_sent() {
        let ports = vec![Str::new("can0"), Str::new("eth0"), Str::new("uart")];
        let sigs = vec![Str::new("imu")];
        let ins = vec![
            v(r#"{"type":"frame","kind":"can","can_id":291,"ext":true,"fd":true,"data":"0102ff","port":"can0","t":5}"#),
            v(r#"{"type":"frame","kind":"eth","data":"abcd","port":"eth0","t":6}"#),
            v(r#"{"type":"signal","name":"imu","value":[0.1,-2.5,1e-05],"t":7}"#),
            v(r#"{"type":"serial","port":"uart","data":"48490a","t_end":99,"t":8}"#),
            v(r#"{"type":"serial","port":"uart","data":"","t":8}"#),
            // not representable: extra key, int signal values, uppercase hex, a false flag
            v(r#"{"type":"frame","kind":"eth","vlan":5,"data":"ab","port":"eth0","t":6}"#),
            v(r#"{"type":"signal","name":"imu","value":[1,2],"t":7}"#),
            v(r#"{"type":"serial","port":"uart","data":"4A","t":8}"#),
            v(r#"{"type":"frame","kind":"can","can_id":1,"ext":false,"data":"","port":"can0","t":5}"#),
            v(r#"{"type":"log","t":1,"line":"x"}"#),
        ];
        let mut buf = Vec::new();
        assert!(encode_step(1000, &ins, &ports, &sigs, &mut buf));
        assert_eq!(buf.len() % 8, 0);
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 16);
        let KernelMsg::Step(t, back) = decode_from_kernel(&buf, &ports, &sigs).unwrap() else { panic!() };
        assert_eq!(t, 1000);
        assert_eq!(back.len(), ins.len());
        for (a, b) in ins.iter().zip(&back) {
            // same values (key order may differ: compare as sorted JSON)
            let canon = |x: &Value| {
                let Value::Obj(o) = x else { panic!() };
                let mut k: Vec<_> = o.0.iter().map(|(k, v)| (k.lossy(), String::from_utf8(json::to_vec(v)).unwrap())).collect();
                k.sort();
                k
            };
            assert_eq!(canon(a), canon(b));
        }
    }

    #[test]
    fn done_record_is_the_canonical_json() {
        let ports = vec![Str::new("can_left_leg"), Str::new("eth0")];
        let mut b = Vec::new();
        let at = begin(&mut b, K_DONE, 3);
        b.extend_from_slice(&2000u64.to_le_bytes());
        b.extend_from_slice(&NONE.to_le_bytes());
        end(&mut b, at);
        let at = begin(&mut b, K_FRAME, 0);
        b.extend_from_slice(&1500u64.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.push(1 | 8);
        b.push(0);
        b.extend_from_slice(&0x141u32.to_le_bytes());
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(&[0xde, 0xad, 0x01]);
        end(&mut b, at);
        let at = begin(&mut b, K_FRAME, 0);
        b.extend_from_slice(&1600u64.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.push(0);
        b.push(1);
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.push(0xab);
        end(&mut b, at);
        json_record(&v(r#"{"type":"signal","t":2000,"name":"imu","value":[1,2.5]}"#), &mut b);
        let d = decode_from_node(&b, &ports).unwrap();
        assert_eq!(
            String::from_utf8(json::to_vec(&d)).unwrap(),
            r#"{"type":"done","t":2000,"wake":null,"out":[{"type":"frame","t":1500,"port":"can_left_leg","kind":"can","can_id":321,"ext":true,"brs":true,"data":"dead01"},{"type":"frame","t":1600,"port":"eth0","kind":"eth","data":"ab"},{"type":"signal","t":2000,"name":"imu","value":[1,2.5]}]}"#
        );
        let mut s = Vec::new();
        encode_stop(7, "completed", &mut s);
        let KernelMsg::Stop(t, r) = decode_from_kernel(&s, &ports, &[]).unwrap() else { panic!() };
        assert_eq!((t, r), (7, Value::str("completed")));
        assert!(decode_from_node(&s, &ports).is_err());
    }
}
