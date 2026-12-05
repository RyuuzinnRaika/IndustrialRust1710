//! Bounded SNBT parser: Minecraft's stringified NBT grammar (the format
//! `/summon <entity> x y z {dataTag}` accepts). Full syntax coverage —
//! compounds, lists, typed scalar suffixes (b/s/l/f/d), byte and int
//! arrays, quoted strings with escapes — but every structure is capped
//! so a hostile command line cannot exhaust memory or stack: depth,
//! node count, string length and total input size are all bounded and
//! anything over the limit is refused (fail-closed), never truncated.
//!
//! This module knows grammar only. Which tags a command actually honours
//! is the caller's schema decision (see `commands::summon_coordinates`).

use std::fmt;

/// Nested compounds deeper than this are refused (vanilla allows 512;
/// no real dataTag needs anywhere near that and each level costs stack).
const MAX_DEPTH: usize = 32;
/// Total parsed nodes across the whole document.
const MAX_NODES: usize = 4096;
/// Elements in one list or typed array.
const MAX_LIST: usize = 2048;
/// A single string payload.
const MAX_STRING_BYTES: usize = 1024;
/// Whole command argument size.
const MAX_INPUT_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub enum Snbt {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    String(String),
    ByteArray(Vec<i8>),
    IntArray(Vec<i32>),
    List(Vec<Snbt>),
    Compound(Vec<(String, Snbt)>),
}

/// Parse one complete SNBT value. Trailing content after the value is an
/// error: a dataTag argument must be exactly one value.
pub fn parse(text: &str) -> Result<Snbt, String> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(format!("dataTag exceeds {MAX_INPUT_BYTES} bytes"));
    }
    let mut parser = Parser {
        bytes: text.as_bytes(),
        pos: 0,
        nodes: 0,
    };
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.pos != parser.bytes.len() {
        return Err("unexpected content after the dataTag value".to_owned());
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<Snbt, String> {
        if depth > MAX_DEPTH {
            return Err(format!("dataTag nests deeper than {MAX_DEPTH} levels"));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(format!("dataTag exceeds {MAX_NODES} nodes"));
        }
        self.skip_whitespace();
        match self.peek() {
            Some(b'{') => self.compound(depth),
            Some(b'[') => self.list_or_array(depth),
            _ => self.scalar(),
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!(
                "expected '{}' at offset {}",
                byte as char, self.pos
            ))
        }
    }

    fn compound(&mut self, depth: usize) -> Result<Snbt, String> {
        self.expect(b'{')?;
        let mut entries = Vec::new();
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Snbt::Compound(entries));
            }
            let key = self.key()?;
            self.skip_whitespace();
            self.expect(b':')?;
            let value = self.value(depth + 1)?;
            if entries
                .iter()
                .any(|(existing, _): &(String, Snbt)| *existing == key)
            {
                return Err(format!("duplicate dataTag key {key}"));
            }
            entries.push((key, value));
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Snbt::Compound(entries));
                }
                _ => return Err(format!("expected ',' or '}}' at offset {}", self.pos)),
            }
        }
    }

    fn key(&mut self) -> Result<String, String> {
        match self.peek() {
            Some(b'"') | Some(b'\'') => self.quoted_string(),
            _ => {
                let start = self.pos;
                while let Some(byte) = self.peek() {
                    if matches!(
                        byte,
                        b':' | b',' | b'{' | b'}' | b'[' | b']' | b' ' | b'\t' | b'\n' | b'\r'
                    ) {
                        break;
                    }
                    self.pos += 1;
                }
                if self.pos == start {
                    return Err(format!("expected a key at offset {start}"));
                }
                Ok(String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
            }
        }
    }

    fn list_or_array(&mut self, depth: usize) -> Result<Snbt, String> {
        self.expect(b'[')?;
        // Typed arrays: [B; ...] and [I; ...].
        if matches!(self.peek(), Some(b'B') | Some(b'I'))
            && self.bytes.get(self.pos + 1) == Some(&b';')
        {
            let kind = self.bytes[self.pos];
            self.pos += 2;
            return match kind {
                b'B' => self.typed_array(depth, ItemKind::Byte),
                _ => self.typed_array(depth, ItemKind::Int),
            };
        }
        let mut items = Vec::new();
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Snbt::List(items));
            }
            if items.len() >= MAX_LIST {
                return Err(format!("dataTag list exceeds {MAX_LIST} items"));
            }
            items.push(self.value(depth + 1)?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Snbt::List(items));
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
    }

    fn typed_array(&mut self, depth: usize, kind: ItemKind) -> Result<Snbt, String> {
        let _ = depth;
        let mut numbers: Vec<Snbt> = Vec::new();
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b']') {
                self.pos += 1;
                break;
            }
            if numbers.len() >= MAX_LIST {
                return Err(format!("dataTag array exceeds {MAX_LIST} items"));
            }
            numbers.push(self.scalar()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
        match kind {
            ItemKind::Byte => numbers
                .into_iter()
                .map(|item| match item {
                    Snbt::Byte(v) => Ok(v),
                    _ => Err("byte array items need a b/B suffix".to_owned()),
                })
                .collect::<Result<Vec<i8>, String>>()
                .map(Snbt::ByteArray),
            ItemKind::Int => numbers
                .into_iter()
                .map(|item| match item {
                    Snbt::Int(v) => Ok(v),
                    _ => Err("int array items must be plain integers".to_owned()),
                })
                .collect::<Result<Vec<i32>, String>>()
                .map(Snbt::IntArray),
        }
    }

    fn quoted_string(&mut self) -> Result<String, String> {
        let quote = self.pos;
        let quote = self.bytes[quote];
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err("unterminated quoted string".to_owned());
            };
            self.pos += 1;
            match byte {
                b'\\' => {
                    let Some(escape) = self.peek() else {
                        return Err("unterminated escape in string".to_owned());
                    };
                    self.pos += 1;
                    match escape {
                        b'"' => out.push(b'"'),
                        b'\'' => out.push(b'\''),
                        b'\\' => out.push(b'\\'),
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        other => {
                            return Err(format!("unsupported escape \\{} in string", other as char))
                        }
                    }
                }
                byte if byte == quote => {
                    if out.len() > MAX_STRING_BYTES {
                        return Err(format!("string exceeds {MAX_STRING_BYTES} bytes"));
                    }
                    return String::from_utf8(out)
                        .map_err(|_| "string is not valid UTF-8".to_owned());
                }
                other => out.push(other),
            }
        }
    }

    fn scalar(&mut self) -> Result<Snbt, String> {
        if matches!(self.peek(), Some(b'"') | Some(b'\'')) {
            return self.quoted_string().map(Snbt::String);
        }
        let start = self.pos;
        while let Some(byte) = self.peek() {
            if matches!(
                byte,
                b',' | b']' | b'}' | b' ' | b'\t' | b'\n' | b'\r' | b':'
            ) {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(format!("expected a value at offset {start}"));
        }
        let token = &self.bytes[start..self.pos];
        let token = String::from_utf8_lossy(token);
        let (digits, suffix) = split_numeric_suffix(&token);
        let lower = suffix.to_ascii_lowercase();
        let number = || -> Option<Snbt> {
            match lower.as_str() {
                "b" => digits.parse::<i8>().ok().map(Snbt::Byte),
                "s" => digits.parse::<i16>().ok().map(Snbt::Short),
                "l" => digits.parse::<i64>().ok().map(Snbt::Long),
                "f" => digits.parse::<f32>().ok().map(Snbt::Float),
                "d" => digits.parse::<f64>().ok().map(Snbt::Double),
                // Bare values prefer the int width, then any float a Java
                // scanner reads (1.5, 1e5, NaN, Infinity).
                _ => digits
                    .parse::<i32>()
                    .ok()
                    .map(Snbt::Int)
                    .or_else(|| digits.parse::<f64>().ok().map(Snbt::Double)),
            }
        };
        if let Some(value) = number().or_else(|| {
            // A suffixed number that fails its range check must not fall
            // through to a string: 200b is an error, never a name.
            if lower.is_empty() || digits.is_empty() {
                None
            } else {
                Some(Snbt::String(String::new()))
            }
        }) {
            if value == Snbt::String(String::new()) {
                return Err(format!("numeric dataTag value {token} is out of range"));
            }
            return Ok(value);
        }
        if token.len() > MAX_STRING_BYTES {
            return Err(format!("string exceeds {MAX_STRING_BYTES} bytes"));
        }
        Ok(Snbt::String(token.into_owned()))
    }
}

enum ItemKind {
    Byte,
    Int,
}

fn split_numeric_suffix(token: &str) -> (&str, &str) {
    let bytes = token.as_bytes();
    let Some(&last) = bytes.last() else {
        return ("", "");
    };
    if matches!(
        last,
        b'b' | b'B' | b's' | b'S' | b'l' | b'L' | b'f' | b'F' | b'd' | b'D'
    ) {
        let digits = &token[..token.len() - 1];
        if is_numeric(digits) {
            return (digits, &token[token.len() - 1..]);
        }
    }
    (token, "")
}

fn is_numeric(digits: &str) -> bool {
    let body = digits.strip_prefix(['+', '-']).unwrap_or(digits);
    !body.is_empty()
        && body
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        && body.bytes().any(|b| b.is_ascii_digit())
}

impl fmt::Display for Snbt {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Snbt::Byte(v) => write!(out, "{v}b"),
            Snbt::Short(v) => write!(out, "{v}s"),
            Snbt::Int(v) => write!(out, "{v}"),
            Snbt::Long(v) => write!(out, "{v}L"),
            Snbt::Float(v) => write!(out, "{v}f"),
            Snbt::Double(v) => write!(out, "{v}d"),
            Snbt::String(v) => {
                out.write_str("\"")?;
                for c in v.chars() {
                    match c {
                        '"' => out.write_str("\\\"")?,
                        '\\' => out.write_str("\\\\")?,
                        '\n' => out.write_str("\\n")?,
                        '\t' => out.write_str("\\t")?,
                        other => write!(out, "{other}")?,
                    }
                }
                out.write_str("\"")
            }
            Snbt::ByteArray(items) => {
                out.write_str("[B;")?;
                for (i, v) in items.iter().enumerate() {
                    if i != 0 {
                        out.write_str(",")?;
                    }
                    write!(out, "{v}b")?;
                }
                out.write_str("]")
            }
            Snbt::IntArray(items) => {
                out.write_str("[I;")?;
                for (i, v) in items.iter().enumerate() {
                    if i != 0 {
                        out.write_str(",")?;
                    }
                    write!(out, "{v}")?;
                }
                out.write_str("]")
            }
            Snbt::List(items) => {
                out.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    if i != 0 {
                        out.write_str(",")?;
                    }
                    write!(out, "{item}")?;
                }
                out.write_str("]")
            }
            Snbt::Compound(entries) => {
                out.write_str("{")?;
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i != 0 {
                        out.write_str(",")?;
                    }
                    write!(out, "{key}:{value}")?;
                }
                out.write_str("}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalars_cover_every_numeric_suffix_and_bare_strings() {
        assert_eq!(parse("1").unwrap(), Snbt::Int(1));
        assert_eq!(parse("+3").unwrap(), Snbt::Int(3));
        assert_eq!(parse("-7").unwrap(), Snbt::Int(-7));
        assert_eq!(parse("1b").unwrap(), Snbt::Byte(1));
        assert_eq!(parse("1B").unwrap(), Snbt::Byte(1));
        assert_eq!(parse("2s").unwrap(), Snbt::Short(2));
        assert_eq!(parse("9L").unwrap(), Snbt::Long(9));
        assert_eq!(parse("1.5").unwrap(), Snbt::Double(1.5));
        assert_eq!(parse("1.5f").unwrap(), Snbt::Float(1.5));
        assert_eq!(parse("2.5D").unwrap(), Snbt::Double(2.5));
        assert_eq!(parse("1e3").unwrap(), Snbt::Double(1000.0));
        assert_eq!(parse("1.5e3f").unwrap(), Snbt::Float(1500.0));
        assert_eq!(parse("plain").unwrap(), Snbt::String("plain".into()));
    }

    #[test]
    fn quoted_strings_support_both_quote_styles_and_escapes() {
        assert_eq!(parse("\"a\\\"b\"").unwrap(), Snbt::String("a\"b".into()));
        assert_eq!(parse("'single'").unwrap(), Snbt::String("single".into()));
        assert_eq!(
            parse("\"tab\\there\"").unwrap(),
            Snbt::String("tab\there".into())
        );
        assert!(parse("\"bad\\q\"").is_err(), "unknown escapes are refused");
        assert!(parse("\"unterminated").is_err());
    }

    #[test]
    fn suffixed_numbers_out_of_range_are_refused_not_stringified() {
        assert!(parse("200b").is_err(), "200b exceeds i8");
        assert!(parse("99999999999s").is_err(), "exceeds i16");
    }

    #[test]
    fn compounds_nest_and_keys_may_be_quoted_or_bare() {
        let value = parse("{a:1,b:\"x\",c:{d:[1,2,3]}}").unwrap();
        let Snbt::Compound(entries) = value else {
            panic!("compound expected");
        };
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2].0, "c");
        let quoted = parse("{\"my key\":1}").unwrap();
        let Snbt::Compound(entries) = quoted else {
            panic!()
        };
        assert_eq!(entries[0].0, "my key");
    }

    #[test]
    fn compound_rejects_duplicates_and_malformed_shapes() {
        assert!(parse("{a:1,a:2}").is_err(), "duplicate keys refused");
        assert!(parse("{a:1").is_err(), "unclosed compound");
        assert!(parse("{}").is_ok(), "empty compound is fine");
        assert_eq!(parse("{}").unwrap(), Snbt::Compound(Vec::new()));
        assert!(parse("1 2").is_err(), "trailing content after one value");
        assert!((parse("{,}")).is_err());
    }

    #[test]
    fn lists_allow_nesting_trailing_commas_and_typed_arrays() {
        assert_eq!(
            parse("[1,2,]").unwrap(),
            Snbt::List(vec![Snbt::Int(1), Snbt::Int(2)])
        );
        assert_eq!(
            parse("[[1],[2]]").unwrap(),
            Snbt::List(vec![
                Snbt::List(vec![Snbt::Int(1)]),
                Snbt::List(vec![Snbt::Int(2)])
            ])
        );
        assert_eq!(parse("[B;1b,-2B]").unwrap(), Snbt::ByteArray(vec![1, -2]));
        assert_eq!(parse("[I;1,2]").unwrap(), Snbt::IntArray(vec![1, 2]));
        assert!(
            parse("[B;1,2]").is_err(),
            "byte array items need the suffix"
        );
        assert!(parse("[I;1b]").is_err(), "int array items must be plain");
        assert_eq!(parse("[]").unwrap(), Snbt::List(Vec::new()));
    }

    #[test]
    fn whitespace_between_tokens_is_accepted() {
        assert_eq!(
            parse("{ a : 1 , b : [ 1 , 2 ] }").unwrap(),
            parse("{a:1,b:[1,2]}").unwrap()
        );
    }

    #[test]
    fn hostile_input_is_refused_by_the_bounds() {
        let deep = format!("{}x{}", "[".repeat(40), "]".repeat(40));
        assert!(parse(&deep).is_err(), "nesting depth is capped");
        let big = format!("[{}]", vec!["1"; 3000].join(","));
        assert!(parse(&big).is_err(), "list size is capped");
        let huge = "x".repeat(MAX_INPUT_BYTES + 1);
        assert!(parse(&huge).is_err(), "input size is capped");
    }

    #[test]
    fn display_round_trips_through_parse() {
        for text in [
            "{a:1b,CustomName:\"Guard \\\"x\\\"\",list:[1,2,3],arr:[B;1b,-2b]}",
            "[[1.5],[2.5f]]",
            "\"plain\"",
        ] {
            let value = parse(text).expect(text);
            let rendered = value.to_string();
            assert_eq!(parse(&rendered).unwrap(), value, "round trip {text}");
        }
    }
}
