//! JSON as Python's `json` module reads and writes it, byte for byte:
//!
//! * `parse` is `json.loads`: strict JSON plus `NaN`, `Infinity` and `-Infinity`; an integer
//!   stays an integer of any size; a number with a fraction or exponent is a float (correctly
//!   rounded); duplicate keys keep the first position and the last value; `\uXXXX` escapes pair
//!   surrogates, and a lone surrogate is kept.
//! * `write` is `json.dumps(v, separators=(",", ":"))` and `write_indent` is
//!   `json.dumps(v, indent=2)`: `ensure_ascii` escaping (everything outside ' '..'~' as `\uXXXX`,
//!   astral code points as surrogate pairs, `\n \r \t \b \f \" \\` short), and floats as Python's
//!   `repr`: the shortest digits that round-trip, positional for 1e-4 <= |x| < 1e16 with a
//!   `.0` when integral, otherwise `d.ddde+XX`.

use crate::value::{decode_cp, encode_cp, Obj, Str, Value};

// ----------------------------------------------------------------------------- floats

/// Python's `float.__repr__` for a finite or non-finite float, as json.dumps writes it
/// (`NaN`, `Infinity`, `-Infinity` for the non-finite ones).
pub fn write_float(f: f64, out: &mut Vec<u8>) {
    if f.is_nan() {
        out.extend_from_slice(b"NaN");
        return;
    }
    if f.is_infinite() {
        out.extend_from_slice(if f > 0.0 { b"Infinity" } else { b"-Infinity" });
        return;
    }
    if f == 0.0 {
        out.extend_from_slice(if f.is_sign_negative() { b"-0.0" } else { b"0.0" });
        return;
    }
    let mut buf = ryu::Buffer::new();
    let s = buf.format_finite(f).as_bytes();
    // ryu's text -> (sign, significant digits, decpt) with value = 0.DIGITS x 10^decpt
    let (neg, s) = if s[0] == b'-' { (true, &s[1..]) } else { (false, s) };
    let (mant, exp) = match s.iter().position(|&c| c == b'e' || c == b'E') {
        Some(p) => (&s[..p], std::str::from_utf8(&s[p + 1..]).unwrap().parse::<i32>().unwrap()),
        None => (s, 0),
    };
    let mut digits = [0u8; 32];
    let mut nd = 0usize;
    let mut int_digits = 0i32;
    let mut seen_point = false;
    let mut leading = true;
    let mut lead_zeros_after_point = 0i32;
    for &c in mant {
        if c == b'.' {
            seen_point = true;
            continue;
        }
        if leading && c == b'0' {
            if seen_point {
                lead_zeros_after_point += 1;
            }
            continue;
        }
        leading = false;
        digits[nd] = c;
        nd += 1;
        if !seen_point {
            int_digits += 1;
        }
    }
    while nd > 1 && digits[nd - 1] == b'0' {
        nd -= 1;
    }
    let decpt = if int_digits > 0 { int_digits + exp } else { exp - lead_zeros_after_point };
    let digits = &digits[..nd];
    if neg {
        out.push(b'-');
    }
    if decpt > -4 && decpt <= 16 {
        if decpt <= 0 {
            out.extend_from_slice(b"0.");
            out.extend(std::iter::repeat_n(b'0', (-decpt) as usize));
            out.extend_from_slice(digits);
        } else if decpt as usize >= nd {
            out.extend_from_slice(digits);
            out.extend(std::iter::repeat_n(b'0', decpt as usize - nd));
            out.extend_from_slice(b".0");
        } else {
            out.extend_from_slice(&digits[..decpt as usize]);
            out.push(b'.');
            out.extend_from_slice(&digits[decpt as usize..]);
        }
    } else {
        out.push(digits[0]);
        if nd > 1 {
            out.push(b'.');
            out.extend_from_slice(&digits[1..]);
        }
        let e = decpt - 1;
        out.push(b'e');
        out.push(if e < 0 { b'-' } else { b'+' });
        let a = e.unsigned_abs();
        if a < 10 {
            out.push(b'0');
        }
        out.extend_from_slice(a.to_string().as_bytes());
    }
}

// ----------------------------------------------------------------------------- writing

const HEX: &[u8; 16] = b"0123456789abcdef";

/// A JSON string with ensure_ascii escaping, from WTF-8 bytes.
#[inline]
pub fn write_str(b: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    let mut i = 0;
    let mut run = 0;
    while i < b.len() {
        let c = b[i];
        if (0x20..0x7f).contains(&c) && c != b'"' && c != b'\\' {
            i += 1;
            continue;
        }
        out.extend_from_slice(&b[run..i]);
        if c < 0x80 {
            match c {
                b'"' => out.extend_from_slice(b"\\\""),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x08 => out.extend_from_slice(b"\\b"),
                0x0c => out.extend_from_slice(b"\\f"),
                _ => u_escape(c as u32, out),
            }
            i += 1;
        } else {
            let (cp, n) = decode_cp(b, i);
            if cp >= 0x10000 {
                let v = cp - 0x10000;
                u_escape(0xd800 | (v >> 10), out);
                u_escape(0xdc00 | (v & 0x3ff), out);
            } else {
                u_escape(cp, out);
            }
            i += n;
        }
        run = i;
    }
    out.extend_from_slice(&b[run..]);
    out.push(b'"');
}

#[inline]
fn u_escape(cp: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(&[b'\\', b'u', HEX[(cp >> 12) as usize & 15], HEX[(cp >> 8) as usize & 15], HEX[(cp >> 4) as usize & 15], HEX[cp as usize & 15]]);
}

#[inline]
pub fn write_i64(i: i64, out: &mut Vec<u8>) {
    let mut buf = [0u8; 20];
    let mut n = i.unsigned_abs();
    let mut p = buf.len();
    loop {
        p -= 1;
        buf[p] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if i < 0 {
        out.push(b'-');
    }
    out.extend_from_slice(&buf[p..]);
}

/// `json.dumps(v, separators=(",", ":"))`.
pub fn write(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Int(i) => write_i64(*i, out),
        Value::UInt(u) => out.extend_from_slice(u.to_string().as_bytes()),
        Value::Big(b) => out.extend_from_slice(b.as_bytes()),
        Value::Float(f) => write_float(*f, out),
        Value::Str(s) => write_str(s.as_bytes(), out),
        Value::Arr(a) => {
            out.push(b'[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write(x, out);
            }
            out.push(b']');
        }
        Value::Obj(o) => write_obj(o, out),
    }
}

pub fn write_obj(o: &Obj, out: &mut Vec<u8>) {
    out.push(b'{');
    for (i, (k, x)) in o.0.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_str(k.as_bytes(), out);
        out.push(b':');
        write(x, out);
    }
    out.push(b'}');
}

pub fn to_vec(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write(v, &mut out);
    out
}

/// `json.dumps(v, indent=2)` (no trailing newline).
pub fn write_indent(v: &Value, level: usize, out: &mut Vec<u8>) {
    let nl = |out: &mut Vec<u8>, lvl: usize| {
        out.push(b'\n');
        out.extend(std::iter::repeat_n(b' ', 2 * lvl));
    };
    match v {
        Value::Arr(a) if !a.is_empty() => {
            out.push(b'[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                nl(out, level + 1);
                write_indent(x, level + 1, out);
            }
            nl(out, level);
            out.push(b']');
        }
        Value::Obj(o) if !o.is_empty() => {
            out.push(b'{');
            for (i, (k, x)) in o.0.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                nl(out, level + 1);
                write_str(k.as_bytes(), out);
                out.extend_from_slice(b": ");
                write_indent(x, level + 1, out);
            }
            nl(out, level);
            out.push(b'}');
        }
        _ => write(v, out),
    }
}

// ----------------------------------------------------------------------------- parsing

/// A json.loads error: the message and the byte offset it is at.
#[derive(Debug)]
pub struct ParseError {
    pub msg: &'static str,
    pub pos: usize,
}

impl ParseError {
    /// Python's form: `MSG: line L column C (char N)`, counting characters, not bytes.
    pub fn describe(&self, doc: &[u8]) -> String {
        let pos = self.pos.min(doc.len());
        let before = &doc[..pos];
        let chars = |b: &[u8]| b.iter().filter(|&&c| (c & 0xc0) != 0x80).count();
        let lineno = before.iter().filter(|&&c| c == b'\n').count() + 1;
        let colno = match before.iter().rposition(|&c| c == b'\n') {
            Some(nl) => chars(&before[nl..]),
            None => chars(before) + 1,
        };
        format!("{}: line {} column {} (char {})", self.msg, lineno, colno, chars(before))
    }
}

type PResult<T> = Result<T, ParseError>;

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    scratch: Vec<u8>,
}

/// `json.loads(text)`. The text must be valid UTF-8 (the caller checks).
pub fn parse(b: &[u8]) -> PResult<Value> {
    let mut p = Parser { b, i: 0, scratch: Vec::new() };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != b.len() {
        return Err(ParseError { msg: "Extra data", pos: p.i });
    }
    Ok(v)
}

impl<'a> Parser<'a> {
    #[inline]
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn lit(&mut self, s: &[u8]) -> bool {
        if self.b[self.i..].starts_with(s) {
            self.i += s.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> PResult<Value> {
        if depth > 900 {
            return Err(ParseError { msg: "maximum recursion depth exceeded", pos: self.i });
        }
        let start = self.i;
        let err = ParseError { msg: "Expecting value", pos: start };
        match self.peek() {
            None => Err(err),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'n') if self.lit(b"null") => Ok(Value::Null),
            Some(b't') if self.lit(b"true") => Ok(Value::Bool(true)),
            Some(b'f') if self.lit(b"false") => Ok(Value::Bool(false)),
            Some(b'N') if self.lit(b"NaN") => Ok(Value::Float(f64::NAN)),
            Some(b'I') if self.lit(b"Infinity") => Ok(Value::Float(f64::INFINITY)),
            Some(b'-') if self.b[self.i..].starts_with(b"-Infinity") => {
                self.i += 9;
                Ok(Value::Float(f64::NEG_INFINITY))
            }
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number().ok_or(err),
            _ => Err(err),
        }
    }

    /// Python's NUMBER_RE: `(-?(?:0|[1-9]\d*))(\.\d+)?([eE][-+]?\d+)?`, matched greedily
    /// with each optional part taken only when complete.
    fn number(&mut self) -> Option<Value> {
        let b = self.b;
        let start = self.i;
        let mut j = start;
        if b[j] == b'-' {
            j += 1;
        }
        match b.get(j) {
            Some(b'0') => j += 1,
            Some(c) if c.is_ascii_digit() => {
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
            }
            _ => return None,
        }
        let int_end = j;
        let mut is_float = false;
        if j + 1 < b.len() && b[j] == b'.' && b[j + 1].is_ascii_digit() {
            j += 2;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            is_float = true;
        }
        if j < b.len() && (b[j] == b'e' || b[j] == b'E') {
            let mut k = j + 1;
            if k < b.len() && (b[k] == b'+' || b[k] == b'-') {
                k += 1;
            }
            if k < b.len() && b[k].is_ascii_digit() {
                while k < b.len() && b[k].is_ascii_digit() {
                    k += 1;
                }
                j = k;
                is_float = true;
            }
        }
        self.i = j;
        let text = unsafe { std::str::from_utf8_unchecked(&b[start..j]) };
        if is_float {
            return Some(Value::Float(text.parse::<f64>().ok()?));
        }
        let text = &text[..int_end - start];
        if let Ok(v) = text.parse::<i64>() {
            return Some(Value::Int(v));
        }
        if let Ok(v) = text.parse::<u64>() {
            return Some(Value::UInt(v));
        }
        Some(Value::Big(text.into()))
    }

    fn string(&mut self) -> PResult<Str> {
        let b = self.b;
        let start = self.i; // the opening quote
        self.i += 1;
        let body = self.i;
        // fast path: no escape
        let mut j = body;
        while j < b.len() {
            let c = b[j];
            if c == b'"' {
                self.i = j + 1;
                return Ok(Str::from_bytes(&b[body..j]));
            }
            if c == b'\\' {
                break;
            }
            if c < 0x20 {
                return Err(ParseError { msg: "Invalid control character at", pos: j });
            }
            j += 1;
        }
        if j >= b.len() {
            return Err(ParseError { msg: "Unterminated string starting at", pos: start });
        }
        let mut out = std::mem::take(&mut self.scratch);
        out.clear();
        out.extend_from_slice(&b[body..j]);
        loop {
            if j >= b.len() {
                self.scratch = out;
                return Err(ParseError { msg: "Unterminated string starting at", pos: start });
            }
            let c = b[j];
            if c == b'"' {
                self.i = j + 1;
                let s = Str::from_bytes(&out);
                self.scratch = out;
                return Ok(s);
            }
            if c < 0x20 {
                self.scratch = out;
                return Err(ParseError { msg: "Invalid control character at", pos: j });
            }
            if c != b'\\' {
                out.push(c);
                j += 1;
                continue;
            }
            let esc = match b.get(j + 1) {
                Some(&e) => e,
                None => {
                    self.scratch = out;
                    return Err(ParseError { msg: "Unterminated string starting at", pos: start });
                }
            };
            match esc {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'/' => out.push(b'/'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => {
                    let Some(mut cp) = hex4(b, j + 2) else {
                        self.scratch = out;
                        return Err(ParseError { msg: "Invalid \\uXXXX escape", pos: j + 1 });
                    };
                    let mut adv = 6;
                    if (0xd800..0xdc00).contains(&cp) && b.get(j + 6) == Some(&b'\\') && b.get(j + 7) == Some(&b'u') {
                        if let Some(lo) = hex4(b, j + 8) {
                            if (0xdc00..0xe000).contains(&lo) {
                                cp = 0x10000 + (((cp - 0xd800) << 10) | (lo - 0xdc00));
                                adv = 12;
                            }
                        }
                    }
                    encode_cp(cp, &mut out);
                    j += adv;
                    continue;
                }
                _ => {
                    self.scratch = out;
                    return Err(ParseError { msg: "Invalid \\escape", pos: j });
                }
            }
            j += 2;
        }
    }

    fn array(&mut self, depth: usize) -> PResult<Value> {
        self.i += 1;
        let mut a = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Arr(a));
        }
        loop {
            a.push(self.value(depth + 1)?);
            self.ws();
            match self.peek() {
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Arr(a));
                }
                Some(b',') => {
                    self.i += 1;
                    self.ws();
                }
                _ => return Err(ParseError { msg: "Expecting ',' delimiter", pos: self.i }),
            }
        }
    }

    fn object(&mut self, depth: usize) -> PResult<Value> {
        self.i += 1;
        let mut o = Obj::new();
        self.ws();
        match self.peek() {
            Some(b'}') => {
                self.i += 1;
                return Ok(Value::Obj(o));
            }
            Some(b'"') => {}
            _ => return Err(ParseError { msg: "Expecting property name enclosed in double quotes", pos: self.i }),
        }
        loop {
            let k = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(ParseError { msg: "Expecting ':' delimiter", pos: self.i });
            }
            self.i += 1;
            self.ws();
            let v = self.value(depth + 1)?;
            o.set(k, v);
            self.ws();
            match self.peek() {
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Obj(o));
                }
                Some(b',') => {
                    self.i += 1;
                    self.ws();
                    if self.peek() != Some(b'"') {
                        return Err(ParseError { msg: "Expecting property name enclosed in double quotes", pos: self.i });
                    }
                }
                _ => return Err(ParseError { msg: "Expecting ',' delimiter", pos: self.i }),
            }
        }
    }
}

fn hex4(b: &[u8], i: usize) -> Option<u32> {
    if i + 4 > b.len() {
        return None;
    }
    let mut v = 0u32;
    for &c in &b[i..i + 4] {
        v = v * 16 + (c as char).to_digit(16)?;
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(x: f64) -> String {
        let mut o = Vec::new();
        write_float(x, &mut o);
        String::from_utf8(o).unwrap()
    }

    /// Expected strings from CPython 3.13: `json.dumps(x)` for each x.
    #[test]
    fn floats_like_python() {
        let cases: &[(f64, &str)] = &[
            (0.0, "0.0"), (-0.0, "-0.0"), (1.0, "1.0"), (100.0, "100.0"), (0.1, "0.1"), (-2.5, "-2.5"),
            (1e-05, "1e-05"), (0.0001, "0.0001"), (0.00012345, "0.00012345"), (1.2345e-05, "1.2345e-05"),
            (1e16, "1e+16"), (1e15, "1000000000000000.0"), (9999999999999998.0, "9999999999999998.0"),
            (1.5e16, "1.5e+16"), (123456789012345678.0, "1.2345678901234568e+17"), (1e22, "1e+22"),
            (1e100, "1e+100"), (1.7976931348623157e308, "1.7976931348623157e+308"), (5e-324, "5e-324"),
            (2.2250738585072014e-308, "2.2250738585072014e-308"), (0.1 + 0.2, "0.30000000000000004"),
            (1.0 / 3.0, "0.3333333333333333"), (123.456, "123.456"), (1e9, "1000000000.0"),
            (100e6, "100000000.0"), (0.5, "0.5"), (12345.678e-10, "1.2345678e-06"), (-1e-7, "-1e-07"),
            (f64::NAN, "NaN"), (f64::INFINITY, "Infinity"), (f64::NEG_INFINITY, "-Infinity"),
            (4.35, "4.35"), (0.30000000000000004, "0.30000000000000004"), (1e-4, "0.0001"), (9.5e-5, "9.5e-05"),
        ];
        for (x, want) in cases {
            assert_eq!(f(*x), *want, "{x:e}");
        }
    }

    /// Expected strings from CPython 3.13: `json.dumps(s)` for each s.
    #[test]
    fn strings_like_python() {
        let cases: &[(&str, &str)] = &[
            ("plain", r#""plain""#),
            ("q\"b\\s/", r#""q\"b\\s/""#),
            ("\n\r\t\u{8}\u{c}\u{0}\u{1f}\u{7f}", r#""\n\r\t\b\f\u0000\u001f\u007f""#),
            ("é", r#""\u00e9""#),
            ("€", r#""\u20ac""#),
            ("😀", r#""\ud83d\ude00""#),
            ("a\u{2028}b", r#""a\u2028b""#),
            ("\u{ffff}\u{10ffff}", r#""\uffff\udbff\udfff""#),
        ];
        for (s, want) in cases {
            let mut o = Vec::new();
            write_str(s.as_bytes(), &mut o);
            assert_eq!(String::from_utf8(o).unwrap(), *want);
        }
    }

    fn rt(s: &str) -> String {
        String::from_utf8(to_vec(&parse(s.as_bytes()).unwrap())).unwrap()
    }

    /// `json.dumps(json.loads(s), separators=(",", ":"))` in CPython 3.13.
    #[test]
    fn round_trips_like_python() {
        let cases: &[(&str, &str)] = &[
            (r#"{"a":1,"b":2,"a":3}"#, r#"{"a":3,"b":2}"#),
            (r#" [1.0, 1e5, 1E-7, -0, -0.0, 12345678901234567890, 123456789012345678901234567890, -9223372036854775809] "#,
             r#"[1.0,100000.0,1e-07,0,-0.0,12345678901234567890,123456789012345678901234567890,-9223372036854775809]"#),
            (r#"[NaN, Infinity, -Infinity, 1e400, -1e400]"#, r#"[NaN,Infinity,-Infinity,Infinity,-Infinity]"#),
            (r#""\ud83d\ude00 \ud800 \udc00x \u00e9 \/""#, r#""\ud83d\ude00 \ud800 \udc00x \u00e9 /""#),
            ("\"raw é 😀\"", r#""raw \u00e9 \ud83d\ude00""#),
            (r#"{"x":{"y":[true,false,null,{}],"z":[]}}"#, r#"{"x":{"y":[true,false,null,{}],"z":[]}}"#),
            ("1.5e+3", "1500.0"),
        ];
        for (s, want) in cases {
            assert_eq!(rt(s), *want, "{s}");
        }
    }

    #[test]
    fn rejects_like_python() {
        for s in ["", "[1,]", "{\"a\" 1}", "01", "1.", "\"\t\"", "[1 2]", "{,}", "nul", "\"abc", "-", "\"\\x\"", "{\"a\":1,}"] {
            assert!(parse(s.as_bytes()).is_err(), "{s}");
        }
        let e = parse(b"{\"a\":}").unwrap_err();
        assert_eq!(e.describe(b"{\"a\":}"), "Expecting value: line 1 column 6 (char 5)");
        let e = parse(b"[1] x").unwrap_err();
        assert_eq!(e.describe(b"[1] x"), "Extra data: line 1 column 5 (char 4)");
    }

    #[test]
    fn indent_like_python() {
        let v = parse(br#"{"a":[1,{"b":[]}],"c":{},"d":"\u00e9"}"#).unwrap();
        let mut o = Vec::new();
        write_indent(&v, 0, &mut o);
        assert_eq!(String::from_utf8(o).unwrap(), "{\n  \"a\": [\n    1,\n    {\n      \"b\": []\n    }\n  ],\n  \"c\": {},\n  \"d\": \"\\u00e9\"\n}");
    }
}

#[cfg(test)]
mod python_vectors {
    //! tests/vectors/json_dumps.txt, written by CPython (tests/gen_vectors.py).
    use super::*;

    fn unhex(h: &str) -> Vec<u8> {
        (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn match_cpython() {
        let text = include_str!("../tests/vectors/json_dumps.txt");
        let mut n = 0;
        for line in text.lines() {
            let mut it = line.splitn(3, ' ');
            let (kind, arg, want) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap_or(""));
            let mut got = Vec::new();
            match kind {
                "f" => write_float(f64::from_bits(u64::from_str_radix(arg, 16).unwrap()), &mut got),
                "s" => write_str(&unhex(arg), &mut got),
                "r" => write(&parse(&unhex(arg)).unwrap(), &mut got),
                _ => panic!("{line}"),
            }
            assert_eq!(String::from_utf8(got).unwrap(), want, "{line}");
            n += 1;
        }
        assert!(n > 10000, "{n}");
    }
}
