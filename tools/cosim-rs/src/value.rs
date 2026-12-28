//! The data model of the kernel: what Python's `json.loads` and `yaml.safe_load` give kernel.py,
//! and the Python operations kernel.py applies to it (`str()`, `repr()`, truthiness, `int()`,
//! `float()`), so that every decision and every recorded byte comes out as it does there.
//!
//! Strings are WTF-8 bytes: UTF-8, except that a lone surrogate (which Python's `json.loads`
//! keeps from a `\udXXX` escape) is stored as its 3-byte generalised UTF-8 form and written back
//! as the same escape. Objects keep insertion order, and setting an existing key keeps its
//! position (a Python dict).

use std::fmt::Write as _;

/// A string: a static literal (a key the kernel writes) or owned bytes.
#[derive(Clone)]
pub enum Str {
    S(&'static [u8]),
    O(Box<[u8]>),
}

impl Default for Str {
    fn default() -> Str {
        Str::S(b"")
    }
}
impl PartialEq for Str {
    fn eq(&self, o: &Str) -> bool {
        self.as_bytes() == o.as_bytes()
    }
}
impl Eq for Str {}
impl std::hash::Hash for Str {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.as_bytes().hash(h)
    }
}
impl PartialOrd for Str {
    fn partial_cmp(&self, o: &Str) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Str {
    fn cmp(&self, o: &Str) -> std::cmp::Ordering {
        self.as_bytes().cmp(o.as_bytes())
    }
}

impl Str {
    pub const fn lit(s: &'static str) -> Str {
        Str::S(s.as_bytes())
    }
    pub fn new(s: &str) -> Str {
        Str::O(s.as_bytes().into())
    }
    pub fn from_bytes(b: &[u8]) -> Str {
        Str::O(b.into())
    }
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Str::S(s) => s,
            Str::O(b) => b,
        }
    }
    /// The text, with lone surrogates (never valid UTF-8) as U+FFFD.
    pub fn lossy(&self) -> String {
        String::from_utf8_lossy(self.as_bytes()).into_owned()
    }
    pub fn eq_str(&self, s: &str) -> bool {
        self.as_bytes() == s.as_bytes()
    }
}

impl std::fmt::Debug for Str {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.lossy())
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Obj(pub Vec<(Str, Value)>);

impl Obj {
    pub fn new() -> Obj {
        Obj(Vec::new())
    }
    pub fn with_capacity(n: usize) -> Obj {
        Obj(Vec::with_capacity(n))
    }
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.get_b(k.as_bytes())
    }
    pub fn get_b(&self, k: &[u8]) -> Option<&Value> {
        self.0.iter().find(|(key, _)| key.as_bytes() == k).map(|(_, v)| v)
    }
    pub fn contains(&self, k: &str) -> bool {
        self.get(k).is_some()
    }
    /// Python's `d[k] = v`: replace in place, or append.
    pub fn set(&mut self, k: Str, v: Value) {
        if let Some(slot) = self.0.iter_mut().find(|(key, _)| *key == k) {
            slot.1 = v;
        } else {
            self.0.push((k, v));
        }
    }
    pub fn set_str(&mut self, k: &str, v: Value) {
        if let Some(slot) = self.0.iter_mut().find(|(key, _)| key.eq_str(k)) {
            slot.1 = v;
        } else {
            self.0.push((Str::new(k), v));
        }
    }
    /// Python's `d.get(k)`, with a missing key and an explicit null both None.
    pub fn get_nn(&self, k: &str) -> Option<&Value> {
        match self.get(k) {
            None | Some(Value::Null) => None,
            v => v,
        }
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    /// An integer above i64::MAX that fits a u64.
    UInt(u64),
    /// Any other integer, as its canonical decimal digits (Python ints are unbounded).
    Big(Box<str>),
    Float(f64),
    Str(Str),
    Arr(Vec<Value>),
    Obj(Obj),
}

impl Value {
    pub fn str(s: &str) -> Value {
        Value::Str(Str::new(s))
    }
    pub fn as_str_bytes_opt(&self) -> Option<&[u8]> {
        match self {
            Value::Str(s) => Some(s.as_bytes()),
            _ => None,
        }
    }
    pub fn is_str(&self, s: &str) -> bool {
        matches!(self, Value::Str(x) if x.eq_str(s))
    }
    pub fn as_obj(&self) -> Option<&Obj> {
        match self {
            Value::Obj(o) => Some(o),
            _ => None,
        }
    }
    /// Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::UInt(u) => *u != 0,
            Value::Big(_) => true,
            Value::Float(f) => *f != 0.0,
            Value::Str(s) => !s.as_bytes().is_empty(),
            Value::Arr(a) => !a.is_empty(),
            Value::Obj(o) => !o.is_empty(),
        }
    }
    /// `isinstance(v, int)` (bool included, as in Python), as an i128 (a Big saturates).
    pub fn int_like(&self) -> Option<i128> {
        match self {
            Value::Bool(b) => Some(*b as i128),
            Value::Int(i) => Some(*i as i128),
            Value::UInt(u) => Some(*u as i128),
            Value::Big(s) => Some(s.parse::<i128>().unwrap_or(if s.starts_with('-') { i128::MIN } else { i128::MAX })),
            _ => None,
        }
    }
    /// What iterating it gives in Python, for the `x or []` loops kernel.py runs over a value
    /// from a node or a topology: a list's items, a dict's keys, a string's characters. None for
    /// anything Python cannot iterate (kernel.py would crash on it with a TypeError).
    pub fn py_iter(&self) -> Option<Vec<Value>> {
        match self {
            v if !v.truthy() => Some(Vec::new()),
            Value::Arr(a) => Some(a.clone()),
            Value::Obj(o) => Some(o.0.iter().map(|(k, _)| Value::Str(k.clone())).collect()),
            Value::Str(s) => Some(wtf8_chars(s.as_bytes()).map(|(a, b)| Value::Str(Str::from_bytes(&s.as_bytes()[a..b]))).collect()),
            _ => None,
        }
    }
}

pub fn int_value(i: i128) -> Value {
    if let Ok(v) = i64::try_from(i) {
        Value::Int(v)
    } else if let Ok(v) = u64::try_from(i) {
        Value::UInt(v)
    } else {
        Value::Big(i.to_string().into())
    }
}

/// Byte ranges of the code points of WTF-8 text.
pub fn wtf8_chars(b: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        if i >= b.len() {
            return None;
        }
        let n = utf8_len(b[i]).min(b.len() - i);
        let r = (i, i + n);
        i += n;
        Some(r)
    })
}

pub fn utf8_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

/// Decodes one generalised-UTF-8 code point (surrogates allowed) at b[i..]; returns (cp, len).
#[inline]
pub fn decode_cp(b: &[u8], i: usize) -> (u32, usize) {
    let c0 = b[i] as u32;
    let n = utf8_len(b[i]);
    if n == 1 || i + n > b.len() {
        return (c0, 1);
    }
    let mut cp = match n {
        2 => c0 & 0x1f,
        3 => c0 & 0x0f,
        _ => c0 & 0x07,
    };
    for k in 1..n {
        cp = (cp << 6) | (b[i + k] as u32 & 0x3f);
    }
    (cp, n)
}

pub fn encode_cp(cp: u32, out: &mut Vec<u8>) {
    if cp < 0x80 {
        out.push(cp as u8);
    } else if cp < 0x800 {
        out.extend_from_slice(&[0xc0 | (cp >> 6) as u8, 0x80 | (cp & 0x3f) as u8]);
    } else if cp < 0x10000 {
        out.extend_from_slice(&[0xe0 | (cp >> 12) as u8, 0x80 | ((cp >> 6) & 0x3f) as u8, 0x80 | (cp & 0x3f) as u8]);
    } else {
        out.extend_from_slice(&[
            0xf0 | (cp >> 18) as u8,
            0x80 | ((cp >> 12) & 0x3f) as u8,
            0x80 | ((cp >> 6) & 0x3f) as u8,
            0x80 | (cp & 0x3f) as u8,
        ]);
    }
}

// ----------------------------------------------------------------------------- Python str() / repr()

/// Python's `str(v)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Str(s) => s.lossy(),
        _ => py_repr(v),
    }
}

/// `str(v)` as bytes, keeping a string's bytes exactly (for comparing with names).
pub fn py_str_bytes(v: &Value) -> std::borrow::Cow<'_, [u8]> {
    match v {
        Value::Str(s) => std::borrow::Cow::Borrowed(s.as_bytes()),
        _ => std::borrow::Cow::Owned(py_repr(v).into_bytes()),
    }
}

/// Python's `repr(v)` of what json.loads / yaml.safe_load built.
pub fn py_repr(v: &Value) -> String {
    let mut s = String::new();
    repr_into(v, &mut s);
    s
}

fn repr_into(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Value::UInt(u) => {
            let _ = write!(out, "{u}");
        }
        Value::Big(b) => out.push_str(b),
        Value::Float(f) => {
            if f.is_nan() {
                out.push_str("nan")
            } else if f.is_infinite() {
                out.push_str(if *f > 0.0 { "inf" } else { "-inf" })
            } else {
                let mut b = Vec::new();
                crate::json::write_float(*f, &mut b);
                out.push_str(std::str::from_utf8(&b).unwrap());
            }
        }
        Value::Str(s) => str_repr_into(s.as_bytes(), out),
        Value::Arr(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                repr_into(x, out);
            }
            out.push(']');
        }
        Value::Obj(o) => {
            out.push('{');
            for (i, (k, x)) in o.0.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                str_repr_into(k.as_bytes(), out);
                out.push_str(": ");
                repr_into(x, out);
            }
            out.push('}');
        }
    }
}

/// Python's repr of a str: single quotes unless it holds a ' and no ".
pub fn str_repr(b: &[u8]) -> String {
    let mut s = String::new();
    str_repr_into(b, &mut s);
    s
}

pub fn str_repr_into(b: &[u8], out: &mut String) {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') { '"' } else { '\'' };
    out.push(quote);
    let mut i = 0;
    while i < b.len() {
        let (cp, n) = decode_cp(b, i);
        i += n;
        match cp {
            0x5c => out.push_str("\\\\"),
            0x09 => out.push_str("\\t"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            c if c == quote as u32 => {
                out.push('\\');
                out.push(quote);
            }
            c if c < 0x20 || c == 0x7f => {
                let _ = write!(out, "\\x{c:02x}");
            }
            c if c < 0x7f => out.push(c as u8 as char),
            c if !py_printable(c) => {
                if c < 0x100 {
                    let _ = write!(out, "\\x{c:02x}");
                } else if c < 0x10000 {
                    let _ = write!(out, "\\u{c:04x}");
                } else {
                    let _ = write!(out, "\\U{c:08x}");
                }
            }
            c => out.push(char::from_u32(c).unwrap_or('\u{fffd}')),
        }
    }
    out.push(quote);
}

/// An approximation of Python's str.isprintable for non-ASCII code points: the control,
/// format, separator, surrogate, private-use and noncharacter ranges that matter in practice.
fn py_printable(c: u32) -> bool {
    !matches!(c,
        0x80..=0xa0 | 0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x1680 | 0x180e
        | 0x2000..=0x200f | 0x2028..=0x202f | 0x205f..=0x2064 | 0x2066..=0x206f | 0x3000
        | 0xd800..=0xdfff | 0xe000..=0xf8ff | 0xfeff | 0xfff9..=0xfffb | 0xfffe | 0xffff
        | 0x110bd | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f
        | 0xf0000..=0x10ffff)
}

/// The first `n` characters of `s` (Python's `s[:n]`).
pub fn trunc_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

// ----------------------------------------------------------------------------- Python int() / float()

/// Python's `int(v)` for what a topology holds.
pub fn py_int(v: &Value) -> Result<i128, String> {
    match v {
        Value::Bool(_) | Value::Int(_) | Value::UInt(_) | Value::Big(_) => Ok(v.int_like().unwrap()),
        Value::Float(f) => {
            if f.is_nan() {
                Err("cannot convert float NaN to integer".into())
            } else if f.is_infinite() {
                Err("cannot convert float infinity to integer".into())
            } else {
                Ok(f.trunc() as i128)
            }
        }
        Value::Str(s) => {
            let t = s.lossy();
            parse_py_int_literal(t.trim()).ok_or_else(|| format!("invalid literal for int() with base 10: {}", str_repr(s.as_bytes())))
        }
        _ => Err(format!("int() argument must be a string, a bytes-like object or a real number, not {}", py_type(v))),
    }
}

fn parse_py_int_literal(t: &str) -> Option<i128> {
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let clean = strip_underscores(digits)?;
    if clean.is_empty() || !clean.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let v: i128 = clean.parse().ok()?;
    Some(if neg { -v } else { v })
}

/// Removes underscores that sit between two digits (PEP 515); None if one does not.
fn strip_underscores(s: &str) -> Option<String> {
    if !s.contains('_') {
        return Some(s.to_string());
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in b.iter().enumerate() {
        if c == b'_' {
            let ok = i > 0 && i + 1 < b.len() && b[i - 1].is_ascii_digit() && b[i + 1].is_ascii_digit();
            if !ok {
                return None;
            }
        } else {
            out.push(c as char);
        }
    }
    Some(out)
}

/// Python's `float(s)` of a string.
pub fn py_float_str(s: &str) -> Option<f64> {
    let t = s.trim();
    let (neg, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let low = body.to_ascii_lowercase();
    let v = if low == "inf" || low == "infinity" {
        f64::INFINITY
    } else if low == "nan" {
        f64::NAN
    } else {
        let clean = strip_underscores(body)?;
        let ok = !clean.is_empty()
            && clean.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-'))
            && clean.bytes().any(|c| c.is_ascii_digit());
        if !ok {
            return None;
        }
        clean.parse::<f64>().ok()?
    };
    Some(if neg { -v } else { v })
}

/// Python's `float(v)`.
pub fn py_float(v: &Value) -> Result<f64, String> {
    match v {
        Value::Bool(b) => Ok(*b as i64 as f64),
        Value::Int(i) => Ok(*i as f64),
        Value::UInt(u) => Ok(*u as f64),
        Value::Big(s) => s.parse::<f64>().map_err(|e| e.to_string()),
        Value::Float(f) => Ok(*f),
        Value::Str(s) => py_float_str(&s.lossy()).ok_or_else(|| format!("could not convert string to float: {}", str_repr(s.as_bytes()))),
        _ => Err(format!("float() argument must be a string or a real number, not {}", py_type(v))),
    }
}

pub fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "'NoneType'",
        Value::Bool(_) => "'bool'",
        Value::Int(_) | Value::UInt(_) | Value::Big(_) => "'int'",
        Value::Float(_) => "'float'",
        Value::Str(_) => "'str'",
        Value::Arr(_) => "'list'",
        Value::Obj(_) => "'dict'",
    }
}

/// Floor division, as Python's `//` on ints.
pub fn floor_div(a: i128, b: i128) -> i128 {
    let q = a / b;
    if (a % b != 0) && ((a < 0) != (b < 0)) {
        q - 1
    } else {
        q
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repr_matches_python() {
        assert_eq!(str_repr(b"talker"), "'talker'");
        assert_eq!(str_repr(b"it's"), "\"it's\"");
        assert_eq!(str_repr(b"a'b\"c"), "'a\\'b\"c'");
        assert_eq!(str_repr(b"x\n\x01\x7f\\"), "'x\\n\\x01\\x7f\\\\'");
        assert_eq!(str_repr("é\u{2028}😀".as_bytes()), "'é\\u2028😀'");
        let mut o = Obj::new();
        o.set_str("a", Value::Arr(vec![Value::Null, Value::Bool(true), Value::Float(1e-5), Value::Float(f64::NAN)]));
        assert_eq!(py_repr(&Value::Obj(o)), "{'a': [None, True, 1e-05, nan]}");
    }

    #[test]
    fn int_and_float_conversions() {
        assert_eq!(py_int(&Value::str(" 1_000 ")).unwrap(), 1000);
        assert!(py_int(&Value::str("1e5")).is_err());
        assert_eq!(py_int(&Value::Float(-1.9)).unwrap(), -1);
        assert_eq!(py_float(&Value::str("1e9")).unwrap(), 1e9);
        assert_eq!(py_float(&Value::str("1_0.5")).unwrap(), 10.5);
        assert!(py_float(&Value::str("1__0")).is_err());
        assert!(py_float_str("-Infinity").unwrap().is_infinite());
        assert_eq!(floor_div(-7, 2), -4);
        assert_eq!(floor_div(7, 2), 3);
    }
}
