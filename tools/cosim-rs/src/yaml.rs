//! YAML as kernel.py reads and writes it: `yaml.safe_load` (PyYAML, YAML 1.1 resolution:
//! `yes`/`on` are booleans, `1e9` without a dot is a string, `0x1f` `017` `1_000` `1:30` are
//! ints, `~` is null, `<<` merges) and `yaml.safe_dump(v, sort_keys=False)` (block style).
//!
//! The parser is libyaml (through unsafe-libyaml, the C library ported to Rust); the resolver
//! and constructors are PyYAML's, re-implemented. Timestamps stay strings (PyYAML would make
//! date objects, which kernel.py cannot pass on as JSON anyway).

use crate::json;
use crate::value::{int_value, Obj, Str, Value};
use std::collections::HashMap;
use std::mem::MaybeUninit;

// ----------------------------------------------------------------------------- resolver

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Implicit {
    Bool,
    Float,
    Int,
    Merge,
    Null,
    Timestamp,
    Value,
    Str,
}

fn all(s: &[u8], f: impl Fn(u8) -> bool) -> bool {
    s.iter().all(|&c| f(c))
}
fn dig_us(c: u8) -> bool {
    c.is_ascii_digit() || c == b'_'
}

/// `[-+]?` stripped.
fn unsign(s: &[u8]) -> &[u8] {
    match s.first() {
        Some(b'-') | Some(b'+') => &s[1..],
        _ => s,
    }
}

/// `(?::[0-5]?[0-9])+` exactly covering s (s starts with ':').
fn sexa_tail(s: &[u8]) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < s.len() {
        if s[i] != b':' {
            return false;
        }
        i += 1;
        let start = i;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
        }
        let d = &s[start..i];
        let ok = match d.len() {
            1 => true,
            2 => d[0] <= b'5',
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

fn exp_part(s: &[u8]) -> bool {
    // (?:[eE][-+][0-9]+)?  -- s is either empty or the whole exponent
    s.is_empty() || (s.len() >= 3 && (s[0] == b'e' || s[0] == b'E') && (s[1] == b'-' || s[1] == b'+') && all(&s[2..], |c| c.is_ascii_digit()))
}

fn is_float(s: &[u8]) -> bool {
    if s.is_empty() || !b"-+0123456789.".contains(&s[0]) {
        return false;
    }
    let u = unsign(s);
    // [-+]?\.(?:inf|Inf|INF)
    if matches!(u, b".inf" | b".Inf" | b".INF") {
        return true;
    }
    // \.(?:nan|NaN|NAN)  (no sign)
    if matches!(s, b".nan" | b".NaN" | b".NAN") {
        return true;
    }
    // \.[0-9][0-9_]*(?:[eE][-+][0-9]+)?  (no sign)
    if s[0] == b'.' && s.len() >= 2 && s[1].is_ascii_digit() {
        let mut i = 2;
        while i < s.len() && dig_us(s[i]) {
            i += 1;
        }
        if exp_part(&s[i..]) {
            return true;
        }
    }
    // [-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?
    if !u.is_empty() && u[0].is_ascii_digit() {
        let mut i = 1;
        while i < u.len() && dig_us(u[i]) {
            i += 1;
        }
        if i < u.len() && u[i] == b'.' {
            let mut j = i + 1;
            while j < u.len() && dig_us(u[j]) {
                j += 1;
            }
            if exp_part(&u[j..]) {
                return true;
            }
        }
        // [-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*
        if i < u.len() && u[i] == b':' {
            if let Some(dot) = u[i..].iter().rposition(|&c| c == b'.') {
                let dot = i + dot;
                if sexa_tail(&u[i..dot]) && all(&u[dot + 1..], dig_us) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_int(s: &[u8]) -> bool {
    if s.is_empty() || !b"-+0123456789".contains(&s[0]) {
        return false;
    }
    let u = unsign(s);
    if u.len() > 2 && u.starts_with(b"0b") && all(&u[2..], |c| c == b'0' || c == b'1' || c == b'_') {
        return true;
    }
    if u.len() > 1 && u[0] == b'0' && all(&u[1..], |c| (b'0'..=b'7').contains(&c) || c == b'_') {
        return true;
    }
    if u == b"0" || (!u.is_empty() && (b'1'..=b'9').contains(&u[0]) && all(&u[1..], dig_us)) {
        return true;
    }
    if u.len() > 2 && u.starts_with(b"0x") && all(&u[2..], |c| c.is_ascii_hexdigit() || c == b'_') {
        return true;
    }
    if !u.is_empty() && (b'1'..=b'9').contains(&u[0]) {
        let mut i = 1;
        while i < u.len() && dig_us(u[i]) {
            i += 1;
        }
        if i < u.len() && sexa_tail(&u[i..]) {
            return true;
        }
    }
    false
}

fn is_timestamp(s: &[u8]) -> bool {
    let d = |c: u8| c.is_ascii_digit();
    if s.len() == 10 && all(&s[..4], d) && s[4] == b'-' && all(&s[5..7], d) && s[7] == b'-' && all(&s[8..10], d) {
        return true;
    }
    // YYYY-M(M)-D(D)(T|[ \t]+)H(H):MM:SS(.f*)?([ \t]*(Z|[-+]H(H)?(:MM)?))?
    let mut i = 0;
    let take = |i: &mut usize, min: usize, max: usize| -> bool {
        let st = *i;
        while *i < s.len() && *i - st < max && d(s[*i]) {
            *i += 1;
        }
        *i - st >= min
    };
    let lit = |i: &mut usize, c: u8| -> bool {
        if *i < s.len() && s[*i] == c {
            *i += 1;
            true
        } else {
            false
        }
    };
    if !(take(&mut i, 4, 4) && lit(&mut i, b'-') && take(&mut i, 1, 2) && lit(&mut i, b'-') && take(&mut i, 1, 2)) {
        return false;
    }
    if i < s.len() && (s[i] == b'T' || s[i] == b't') {
        i += 1;
    } else {
        let st = i;
        while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
            i += 1;
        }
        if i == st {
            return false;
        }
    }
    if !(take(&mut i, 1, 2) && lit(&mut i, b':') && take(&mut i, 2, 2) && lit(&mut i, b':') && take(&mut i, 2, 2)) {
        return false;
    }
    if lit(&mut i, b'.') {
        while i < s.len() && d(s[i]) {
            i += 1;
        }
    }
    if i == s.len() {
        return true;
    }
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    if lit(&mut i, b'Z') {
        return i == s.len();
    }
    if i < s.len() && (s[i] == b'-' || s[i] == b'+') {
        i += 1;
        if !take(&mut i, 1, 2) {
            return false;
        }
        if lit(&mut i, b':') && !take(&mut i, 2, 2) {
            return false;
        }
        return i == s.len();
    }
    false
}

/// PyYAML's implicit resolver for a plain scalar.
pub fn resolve(s: &[u8]) -> Implicit {
    if s.is_empty() {
        return Implicit::Null;
    }
    let first = s[0];
    if b"yYnNtTfFoO".contains(&first)
        && matches!(
            s,
            b"yes" | b"Yes" | b"YES" | b"no" | b"No" | b"NO" | b"true" | b"True" | b"TRUE" | b"false" | b"False" | b"FALSE" | b"on" | b"On" | b"ON" | b"off" | b"Off" | b"OFF"
        )
    {
        return Implicit::Bool;
    }
    if is_float(s) {
        return Implicit::Float;
    }
    if is_int(s) {
        return Implicit::Int;
    }
    if s == b"<<" {
        return Implicit::Merge;
    }
    if matches!(s, b"~" | b"null" | b"Null" | b"NULL") {
        return Implicit::Null;
    }
    if first.is_ascii_digit() && is_timestamp(s) {
        return Implicit::Timestamp;
    }
    if s == b"=" {
        return Implicit::Value;
    }
    Implicit::Str
}

// ----------------------------------------------------------------------------- constructors

fn construct_bool(s: &str) -> Result<Value, String> {
    match s.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Ok(Value::Bool(true)),
        "no" | "false" | "off" => Ok(Value::Bool(false)),
        _ => Err(format!("invalid boolean {s:?}")),
    }
}

fn int_radix(s: &str, radix: u32) -> Result<i128, String> {
    i128::from_str_radix(s, radix).map_err(|_| format!("invalid int literal {s:?}"))
}

fn construct_int(raw: &str) -> Result<Value, String> {
    let v: String = raw.chars().filter(|&c| c != '_').collect();
    if v.is_empty() {
        return Err(format!("invalid int literal {raw:?}"));
    }
    let (sign, v) = match v.as_bytes()[0] {
        b'-' => (-1i128, &v[1..]),
        b'+' => (1, &v[1..]),
        _ => (1, &v[..]),
    };
    let mag = if v == "0" {
        0
    } else if let Some(r) = v.strip_prefix("0b") {
        int_radix(r, 2)?
    } else if let Some(r) = v.strip_prefix("0x") {
        int_radix(r, 16)?
    } else if v.starts_with('0') {
        int_radix(v, 8)?
    } else if v.contains(':') {
        let mut total = 0i128;
        let mut base = 1i128;
        for part in v.split(':').rev() {
            total += int_radix(part, 10)? * base;
            base *= 60;
        }
        total
    } else {
        // decimal: may exceed i128 -- keep the digits then
        return match v.parse::<i128>() {
            Ok(m) => Ok(int_value(sign * m)),
            Err(_) if !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()) => {
                let t = v.trim_start_matches('0');
                Ok(Value::Big(format!("{}{}", if sign < 0 { "-" } else { "" }, t).into()))
            }
            Err(_) => Err(format!("invalid int literal {raw:?}")),
        };
    };
    Ok(int_value(sign * mag))
}

fn construct_float(raw: &str) -> Result<Value, String> {
    let v: String = raw.chars().filter(|&c| c != '_').collect::<String>().to_ascii_lowercase();
    if v.is_empty() {
        return Err(format!("invalid float literal {raw:?}"));
    }
    let (sign, v) = match v.as_bytes()[0] {
        b'-' => (-1.0, &v[1..]),
        b'+' => (1.0, &v[1..]),
        _ => (1.0, &v[..]),
    };
    let f = if v == ".inf" {
        f64::INFINITY
    } else if v == ".nan" {
        f64::NAN
    } else if v.contains(':') {
        let mut total = 0.0f64;
        let mut base = 1.0f64;
        for part in v.split(':').rev() {
            let d = crate::value::py_float_str(part).ok_or_else(|| format!("invalid float literal {raw:?}"))?;
            total += d * base;
            base *= 60.0;
        }
        total
    } else {
        crate::value::py_float_str(v).ok_or_else(|| format!("invalid float literal {raw:?}"))?
    };
    Ok(Value::Float(sign * f))
}

const TAG_PREFIX: &str = "tag:yaml.org,2002:";

fn construct_scalar(value: &[u8], tag: Option<&[u8]>, plain: bool) -> Result<Value, String> {
    let text = std::str::from_utf8(value).map_err(|e| e.to_string())?;
    let kind = match tag {
        None if plain => resolve(value),
        None => Implicit::Str,
        Some(b"!") => Implicit::Str,
        Some(t) => {
            let t = std::str::from_utf8(t).unwrap_or("");
            match t.strip_prefix(TAG_PREFIX) {
                Some("str") => Implicit::Str,
                Some("int") => Implicit::Int,
                Some("float") => Implicit::Float,
                Some("bool") => Implicit::Bool,
                Some("null") => Implicit::Null,
                Some("merge") => Implicit::Merge,
                Some("timestamp") => Implicit::Timestamp,
                _ => return Err(format!("could not determine a constructor for the tag {t:?}")),
            }
        }
    };
    Ok(match kind {
        Implicit::Bool => construct_bool(text)?,
        Implicit::Float => construct_float(text)?,
        Implicit::Int => construct_int(text)?,
        Implicit::Null => Value::Null,
        Implicit::Merge | Implicit::Timestamp | Implicit::Value | Implicit::Str => Value::Str(Str::from_bytes(value)),
    })
}

/// A mapping key as `json.dumps` writes a non-string key.
fn key_str(k: &Value) -> Result<Str, String> {
    Ok(match k {
        Value::Str(s) => s.clone(),
        Value::Null => Str::new("null"),
        Value::Bool(b) => Str::new(if *b { "true" } else { "false" }),
        Value::Float(_) | Value::Int(_) | Value::UInt(_) | Value::Big(_) => Str::from_bytes(&json::to_vec(k)),
        _ => return Err("found unhashable key".into()),
    })
}

// ----------------------------------------------------------------------------- the event walk

enum Frame {
    Seq { anchor: Option<Vec<u8>>, items: Vec<Value> },
    Map { anchor: Option<Vec<u8>>, pairs: Vec<(Value, Value, bool)>, key: Option<(Value, bool)> },
}

struct LibYaml {
    parser: Box<MaybeUninit<unsafe_libyaml::yaml_parser_t>>,
    _input: Vec<u8>,
}

impl Drop for LibYaml {
    fn drop(&mut self) {
        unsafe { unsafe_libyaml::yaml_parser_delete(self.parser.as_mut_ptr()) }
    }
}

unsafe fn cbytes(p: *const u8) -> Option<Vec<u8>> {
    if p.is_null() {
        return None;
    }
    Some(unsafe { std::ffi::CStr::from_ptr(p as *const std::ffi::c_char) }.to_bytes().to_vec())
}

/// `yaml.safe_load(text)`.
pub fn load(text: &[u8]) -> Result<Value, String> {
    let mut ly = LibYaml { parser: Box::new(MaybeUninit::uninit()), _input: text.to_vec() };
    let parser = ly.parser.as_mut_ptr();
    unsafe {
        if unsafe_libyaml::yaml_parser_initialize(parser).fail {
            return Err("libyaml: out of memory".into());
        }
        unsafe_libyaml::yaml_parser_set_encoding(parser, unsafe_libyaml::YAML_UTF8_ENCODING);
        unsafe_libyaml::yaml_parser_set_input_string(parser, ly._input.as_ptr(), ly._input.len() as u64);
    }
    let mut stack: Vec<Frame> = Vec::new();
    let mut anchors: HashMap<Vec<u8>, Value> = HashMap::new();
    let mut docs: Vec<Value> = Vec::new();
    loop {
        let mut ev = MaybeUninit::<unsafe_libyaml::yaml_event_t>::uninit();
        let evp = ev.as_mut_ptr();
        if unsafe { unsafe_libyaml::yaml_parser_parse(parser, evp) }.fail {
            // libyaml keeps the problem private: let serde_yaml (same parser) word it
            let why = match serde_yaml::from_slice::<serde_yaml::Value>(text) {
                Err(e) => e.to_string(),
                Ok(_) => "invalid YAML".to_string(),
            };
            return Err(why);
        }
        // (node value, its anchor, is it a plain `<<` key) once a node is complete
        let mut done: Option<(Value, Option<Vec<u8>>, bool)> = None;
        let e = unsafe { &*evp };
        let mut end = false;
        let res: Result<(), String> = (|| {
            match e.type_ {
                unsafe_libyaml::YAML_STREAM_END_EVENT => end = true,
                unsafe_libyaml::YAML_ALIAS_EVENT => {
                    let a = unsafe { cbytes(e.data.alias.anchor) }.unwrap_or_default();
                    let v = anchors.get(&a).cloned().ok_or_else(|| format!("found undefined alias {:?}", String::from_utf8_lossy(&a)))?;
                    done = Some((v, None, false));
                }
                unsafe_libyaml::YAML_SCALAR_EVENT => {
                    let s = unsafe { &e.data.scalar };
                    let value = unsafe { std::slice::from_raw_parts(s.value, s.length as usize) };
                    let tag = unsafe { cbytes(s.tag) };
                    let plain = s.style == unsafe_libyaml::YAML_PLAIN_SCALAR_STYLE;
                    let is_merge = plain && tag.is_none() && value == b"<<"
                        || tag.as_deref() == Some(b"tag:yaml.org,2002:merge".as_slice());
                    let v = construct_scalar(value, tag.as_deref(), plain)?;
                    done = Some((v, unsafe { cbytes(s.anchor) }, is_merge));
                }
                unsafe_libyaml::YAML_SEQUENCE_START_EVENT => {
                    let s = unsafe { &e.data.sequence_start };
                    if let Some(t) = unsafe { cbytes(s.tag) } {
                        if t != b"tag:yaml.org,2002:seq" && t != b"!" {
                            return Err(format!("could not determine a constructor for the tag {:?}", String::from_utf8_lossy(&t)));
                        }
                    }
                    stack.push(Frame::Seq { anchor: unsafe { cbytes(s.anchor) }, items: Vec::new() });
                }
                unsafe_libyaml::YAML_MAPPING_START_EVENT => {
                    let s = unsafe { &e.data.mapping_start };
                    if let Some(t) = unsafe { cbytes(s.tag) } {
                        if t != b"tag:yaml.org,2002:map" && t != b"!" {
                            return Err(format!("could not determine a constructor for the tag {:?}", String::from_utf8_lossy(&t)));
                        }
                    }
                    stack.push(Frame::Map { anchor: unsafe { cbytes(s.anchor) }, pairs: Vec::new(), key: None });
                }
                unsafe_libyaml::YAML_SEQUENCE_END_EVENT => {
                    if let Some(Frame::Seq { anchor, items }) = stack.pop() {
                        done = Some((Value::Arr(items), anchor, false));
                    }
                }
                unsafe_libyaml::YAML_MAPPING_END_EVENT => {
                    if let Some(Frame::Map { anchor, pairs, .. }) = stack.pop() {
                        done = Some((Value::Obj(build_mapping(pairs)?), anchor, false));
                    }
                }
                _ => {}
            }
            Ok(())
        })();
        unsafe { unsafe_libyaml::yaml_event_delete(evp) };
        res?;
        if let Some((v, anchor, is_merge)) = done {
            if let Some(a) = anchor {
                anchors.insert(a, v.clone());
            }
            match stack.last_mut() {
                None => docs.push(v),
                Some(Frame::Seq { items, .. }) => items.push(v),
                Some(Frame::Map { pairs, key, .. }) => match key.take() {
                    None => *key = Some((v, is_merge)),
                    Some((k, m)) => pairs.push((k, v, m)),
                },
            }
        }
        if end {
            break;
        }
    }
    match docs.len() {
        0 => Ok(Value::Null),
        1 => Ok(docs.pop().unwrap()),
        _ => Err("expected a single document in the stream, but found another document".into()),
    }
}

/// PyYAML's flatten_mapping + construct_mapping: merged pairs first (a merge list's later
/// mappings before its earlier ones), then the mapping's own; a dict built by assignment.
fn build_mapping(pairs: Vec<(Value, Value, bool)>) -> Result<Obj, String> {
    let mut merge: Vec<(Str, Value)> = Vec::new();
    let mut own: Vec<(Value, Value)> = Vec::new();
    for (k, v, is_merge) in pairs {
        if is_merge {
            match v {
                Value::Obj(o) => merge.extend(o.0),
                Value::Arr(items) => {
                    let mut subs = Vec::new();
                    for it in items {
                        match it {
                            Value::Obj(o) => subs.push(o),
                            _ => return Err("expected a mapping for merging".into()),
                        }
                    }
                    for o in subs.into_iter().rev() {
                        merge.extend(o.0);
                    }
                }
                _ => return Err("expected a mapping or list of mappings for merging".into()),
            }
        } else {
            own.push((k, v));
        }
    }
    let mut o = Obj::with_capacity(merge.len() + own.len());
    for (k, v) in merge {
        o.set(k, v);
    }
    for (k, v) in own {
        o.set(key_str(&k)?, v);
    }
    Ok(o)
}

// ----------------------------------------------------------------------------- the emitter

/// `yaml.safe_dump(v, sort_keys=False)`: block style, 2-space indent, sequences in a mapping
/// not indented, strings plain when PyYAML would leave them plain, else quoted.
pub fn dump(v: &Value) -> String {
    let mut out = String::new();
    match v {
        Value::Obj(o) if !o.is_empty() => emit_map(o, 0, &mut out),
        Value::Arr(a) if !a.is_empty() => emit_seq(a, 0, &mut out),
        _ => {
            out.push_str(&scalar(v, false));
            out.push('\n');
        }
    }
    out
}

fn pad(out: &mut String, n: usize) {
    for _ in 0..n {
        out.push(' ');
    }
}

fn emit_map(o: &Obj, indent: usize, out: &mut String) {
    for (i, (k, v)) in o.0.iter().enumerate() {
        if i > 0 {
            pad(out, indent);
        }
        out.push_str(&str_scalar(k.as_bytes(), true));
        out.push(':');
        match v {
            Value::Obj(m) if !m.is_empty() => {
                out.push('\n');
                pad(out, indent + 2);
                emit_map(m, indent + 2, out);
            }
            Value::Arr(a) if !a.is_empty() => {
                out.push('\n');
                pad(out, indent);
                emit_seq(a, indent, out);
            }
            _ => {
                out.push(' ');
                out.push_str(&scalar(v, false));
                out.push('\n');
            }
        }
    }
}

fn emit_seq(a: &[Value], indent: usize, out: &mut String) {
    for (i, v) in a.iter().enumerate() {
        if i > 0 {
            pad(out, indent);
        }
        out.push_str("- ");
        match v {
            Value::Obj(m) if !m.is_empty() => emit_map(m, indent + 2, out),
            Value::Arr(s) if !s.is_empty() => emit_seq(s, indent + 2, out),
            _ => {
                out.push_str(&scalar(v, false));
                out.push('\n');
            }
        }
    }
}

fn scalar(v: &Value, key: bool) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => (if *b { "true" } else { "false" }).into(),
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        Value::Big(b) => b.to_string(),
        Value::Float(f) => {
            if f.is_nan() {
                ".nan".into()
            } else if f.is_infinite() {
                (if *f > 0.0 { ".inf" } else { "-.inf" }).into()
            } else {
                let mut b = Vec::new();
                json::write_float(*f, &mut b);
                let s = String::from_utf8(b).unwrap().to_ascii_lowercase();
                if !s.contains('.') && s.contains('e') {
                    s.replacen('e', ".0e", 1)
                } else {
                    s
                }
            }
        }
        Value::Str(s) => str_scalar(s.as_bytes(), key),
        Value::Arr(_) => "[]".into(),
        Value::Obj(_) => "{}".into(),
    }
}

/// A string as PyYAML's emitter would choose: plain if the plain form resolves back to a
/// string and has no indicator in a place that matters, single-quoted if printable ASCII on
/// one line, else double-quoted with escapes.
fn str_scalar(b: &[u8], key: bool) -> String {
    let printable_ascii = b.iter().all(|&c| (0x20..0x7f).contains(&c));
    if printable_ascii && plain_ok(b, key) {
        return String::from_utf8(b.to_vec()).unwrap();
    }
    if printable_ascii && !b.is_empty() && b[0] != b' ' && b[b.len() - 1] != b' ' || printable_ascii && b.is_empty() {
        return format!("'{}'", String::from_utf8(b.to_vec()).unwrap().replace('\'', "''"));
    }
    let mut out = String::from("\"");
    let mut i = 0;
    while i < b.len() {
        let (cp, n) = crate::value::decode_cp(b, i);
        i += n;
        match cp {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x00 => out.push_str("\\0"),
            c if (0x20..0x7f).contains(&c) => out.push(c as u8 as char),
            c if c < 0x100 => out.push_str(&format!("\\x{c:02X}")),
            c if c < 0x10000 => out.push_str(&format!("\\u{c:04X}")),
            c => out.push_str(&format!("\\U{c:08X}")),
        }
    }
    out.push('"');
    out
}

fn plain_ok(b: &[u8], _key: bool) -> bool {
    if b.is_empty() || resolve(b) != Implicit::Str {
        return false;
    }
    if b.starts_with(b"---") || b.starts_with(b"...") {
        return false;
    }
    if b[0] == b' ' || b[b.len() - 1] == b' ' {
        return false;
    }
    let first = b[0];
    if b"#,[]{}&*!|>'\"%@`".contains(&first) {
        return false;
    }
    let followed_ws = |i: usize| i + 1 >= b.len() || b[i + 1] == b' ';
    if (first == b'-' || first == b'?' || first == b':') && followed_ws(0) {
        return false;
    }
    for i in 0..b.len() {
        let c = b[i];
        if c == b':' && followed_ws(i) {
            return false;
        }
        if c == b'#' && i > 0 && b[i - 1] == b' ' {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(text: &str) -> String {
        String::from_utf8(json::to_vec(&load(text.as_bytes()).unwrap())).unwrap()
    }

    /// Expected: `json.dumps(yaml.safe_load(text), separators=(",", ":"))` with PyYAML 6.0.
    #[test]
    fn resolves_like_pyyaml() {
        let cases: &[(&str, &str)] = &[
            ("a: 1e9", r#"{"a":"1e9"}"#),
            ("a: 1.0e+9", r#"{"a":1000000000.0}"#),
            ("a: 100000000.0", r#"{"a":100000000.0}"#),
            ("[yes, No, on, OFF, true, y, n]", r#"[true,false,true,false,true,"y","n"]"#),
            ("[0x1f, 017, 0b101, 1_000, 1:30, -0, +5, 09, 0o17]", r#"[31,15,5,1000,90,0,5,"09","0o17"]"#),
            ("[~, null, Null, '']", r#"[null,null,null,""]"#),
            ("a:\nb: 1", r#"{"a":null,"b":1}"#),
            ("[.inf, -.Inf, 1., .5, 1:30.5, 1_0.5]", r#"[Infinity,-Infinity,1.0,0.5,90.5,10.5]"#),
            ("[2024-01-02, '1', \"2\", !!str 3, !!int '4', !!float '5']", r#"["2024-01-02","1","2","3",4,5.0]"#),
            ("[$LOCKSTEP, tcp:127.0.0.1:5, a.b]", r#"["$LOCKSTEP","tcp:127.0.0.1:5","a.b"]"#),
            ("{1: a, 1.5: b, null: d}", r#"{"1":"a","1.5":"b","null":"d"}"#),
            ("a: &x {p: 1, q: 2}\nb: {<<: *x, q: 3, r: 4}", r#"{"a":{"p":1,"q":2},"b":{"p":1,"q":3,"r":4}}"#),
            ("{a: 1, b: 2, a: 3}", r#"{"a":3,"b":2}"#),
            ("123456789012345678901234567890", "123456789012345678901234567890"),
            ("", "null"),
        ];
        for (text, want) in cases {
            assert_eq!(j(text), *want, "{text}");
        }
        assert!(load(b"a: [").is_err());
        assert!(load(b"a: !!python/object x").is_err());
        assert!(load(b"--- 1\n--- 2\n").is_err());
    }

    #[test]
    fn dump_round_trips() {
        let text = "name: t\nnodes:\n  a:\n    cmd: [python3, x.py, --lockstep, $LOCKSTEP]\n    args: {s: [1, 2], e: {}, l: [], f: 1.0e-05, b: 'yes', n: '1', x: 'a: b', y: '#c', z: \"é\\n\"}\nwires:\n- [a.u, b.v, {baud: 115200}]\n";
        let v = load(text.as_bytes()).unwrap();
        let back = load(dump(&v).as_bytes()).unwrap();
        assert_eq!(json::to_vec(&v), json::to_vec(&back), "{}", dump(&v));
    }
}
