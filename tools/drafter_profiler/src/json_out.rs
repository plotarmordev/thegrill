//! Minimal JSON value, strict parser and deterministic writer. `J::f` turns NaN and infinity into
//! null, so a missing signal can never be printed as a fake `0.0`.

use std::fmt::Write as _;

#[derive(Clone, Debug, PartialEq)]
pub enum J {
    N,
    B(bool),
    U(u64),
    F(f64),
    S(String),
    A(Vec<J>),
    O(Vec<(String, J)>),
}

impl J {
    pub fn f(x: f64) -> J {
        if x.is_finite() {
            J::F(x)
        } else {
            J::N
        }
    }

    /// `100 * n / d`, or null when `d` is zero.
    pub fn pct(n: u64, d: u64) -> J {
        if d > 0 {
            J::f(100.0 * n as f64 / d as f64)
        } else {
            J::N
        }
    }

    pub fn s(s: impl Into<String>) -> J {
        J::S(s.into())
    }

    pub fn o(pairs: Vec<(&str, J)>) -> J {
        J::O(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    pub fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::O(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn num(&self) -> Option<f64> {
        match self {
            J::F(x) => Some(*x),
            J::U(u) => Some(*u as f64),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            J::S(s) => Some(s),
            _ => None,
        }
    }

    pub fn is_scalar(&self) -> bool {
        !matches!(self, J::A(_) | J::O(_))
    }
}

/// Compact deterministic JSON text; floats are rounded to 6 decimals so output is stable across
/// hosts whose libm differs in the last bits.
pub fn to_text(j: &J) -> String {
    let mut out = String::new();
    write(&mut out, j);
    out
}

fn write(out: &mut String, j: &J) {
    match j {
        J::N => out.push_str("null"),
        J::B(b) => out.push_str(if *b { "true" } else { "false" }),
        J::U(u) => {
            let _ = write!(out, "{u}");
        }
        J::F(x) => {
            if x.is_finite() {
                let _ = write!(out, "{}", (x * 1e6).round() / 1e6);
            } else {
                out.push_str("null");
            }
        }
        J::S(s) => write_str(out, s),
        J::A(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(out, v);
            }
            out.push(']');
        }
        J::O(pairs) => {
            out.push('{');
            for (i, (k, v)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_str(out, k);
                out.push(':');
                write(out, v);
            }
            out.push('}');
        }
    }
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Strict JSON parser for `--curve` files. Rejects trailing data, deep nesting and non-finite
/// numbers instead of guessing.
pub fn parse(text: &str) -> Result<J, String> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.s.len() {
        return Err(format!("trailing bytes at offset {}", p.i));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while matches!(self.s.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.s.get(self.i) == Some(&c);
        if hit {
            self.i += 1;
        }
        hit
    }

    fn value(&mut self, depth: u32) -> Result<J, String> {
        if depth > 64 {
            return Err("JSON nesting deeper than 64".into());
        }
        match self.s.get(self.i) {
            Some(b'{') => {
                self.i += 1;
                let mut pairs = Vec::new();
                self.ws();
                if self.eat(b'}') {
                    return Ok(J::O(pairs));
                }
                loop {
                    self.ws();
                    let key = self.string()?;
                    self.ws();
                    if !self.eat(b':') {
                        return Err(self.err("expected ':'"));
                    }
                    self.ws();
                    let val = self.value(depth + 1)?;
                    pairs.push((key, val));
                    self.ws();
                    if self.eat(b'}') {
                        return Ok(J::O(pairs));
                    }
                    if !self.eat(b',') {
                        return Err(self.err("expected ',' or '}'"));
                    }
                }
            }
            Some(b'[') => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat(b']') {
                    return Ok(J::A(items));
                }
                loop {
                    self.ws();
                    items.push(self.value(depth + 1)?);
                    self.ws();
                    if self.eat(b']') {
                        return Ok(J::A(items));
                    }
                    if !self.eat(b',') {
                        return Err(self.err("expected ',' or ']'"));
                    }
                }
            }
            Some(b'"') => self.string().map(J::S),
            Some(b't') => self.literal("true", J::B(true)),
            Some(b'f') => self.literal("false", J::B(false)),
            Some(b'n') => self.literal("null", J::N),
            Some(c) if c.is_ascii_digit() || *c == b'-' => self.number(),
            _ => Err(self.err("unexpected byte")),
        }
    }

    fn err(&self, what: &str) -> String {
        format!("{what} at offset {}", self.i)
    }

    fn literal(&mut self, word: &str, j: J) -> Result<J, String> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(j)
        } else {
            Err(self.err("bad literal"))
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while matches!(self.s.get(self.i), Some(c) if c.is_ascii_digit()) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Result<J, String> {
        let start = self.i;
        self.eat(b'-');
        if self.digits() == 0 {
            return Err(self.err("bad number"));
        }
        if self.eat(b'.') && self.digits() == 0 {
            return Err(self.err("bad fraction"));
        }
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if self.digits() == 0 {
                return Err(self.err("bad exponent"));
            }
        }
        match std::str::from_utf8(&self.s[start..self.i])
            .ok()
            .and_then(|t| t.parse::<f64>().ok())
        {
            Some(x) if x.is_finite() => Ok(J::F(x)),
            _ => Err(self.err("number is not a finite f64")),
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let hex = self
            .s
            .get(self.i..self.i + 4)
            .ok_or_else(|| self.err("short \\u escape"))?;
        let text = std::str::from_utf8(hex).map_err(|_| self.err("bad \\u escape"))?;
        let v = u32::from_str_radix(text, 16).map_err(|_| self.err("bad \\u escape"))?;
        self.i += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, String> {
        if !self.eat(b'"') {
            return Err(self.err("expected string"));
        }
        let mut out = String::new();
        loop {
            let c = self
                .s
                .get(self.i)
                .copied()
                .ok_or_else(|| self.err("unterminated string"))?;
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = self
                        .s
                        .get(self.i)
                        .copied()
                        .ok_or_else(|| self.err("unterminated escape"))?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => out.push(char::from_u32(self.code_point()?).unwrap_or('\u{fffd}')),
                        _ => return Err(self.err("bad escape")),
                    }
                }
                c if c < 0x20 => return Err(self.err("control character in string")),
                _ => {
                    self.i -= 1;
                    let start = self.i;
                    while !matches!(self.s.get(self.i), None | Some(b'"' | b'\\'))
                        && self.s[self.i] >= 0x20
                    {
                        self.i += 1;
                    }
                    let raw = self
                        .s
                        .get(start..self.i)
                        .ok_or_else(|| self.err("unterminated string"))?;
                    out.push_str(std::str::from_utf8(raw).map_err(|_| self.err("invalid UTF-8"))?);
                }
            }
        }
    }

    fn code_point(&mut self) -> Result<u32, String> {
        let hi = self.hex4()?;
        if !(0xd800..0xdc00).contains(&hi) {
            return Ok(if (0xdc00..0xe000).contains(&hi) {
                0xfffd
            } else {
                hi
            });
        }
        if self.s.get(self.i) == Some(&b'\\') && self.s.get(self.i + 1) == Some(&b'u') {
            self.i += 2;
            let lo = self.hex4()?;
            if (0xdc00..0xe000).contains(&lo) {
                return Ok(0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00));
            }
        }
        Ok(0xfffd)
    }
}
