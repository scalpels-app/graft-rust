//! PHP's `serialize()` format, as Laravel Classic stores cache values and
//! queued jobs, converted to and from JSON.

use std::fmt::Write as _;

use serde_json::{Map, Number, Value};

/// Writes a JSON value as PHP's `serialize()` would write the PHP value
/// `json_decode($json, true)` gives: objects become associative arrays in
/// their key order, and arrays become lists.
pub(crate) fn serialize(value: &Value) -> String {
    let mut out = String::new();
    write(&mut out, value);
    out
}

fn write(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("N;"),
        Value::Bool(b) => out.push_str(if *b { "b:1;" } else { "b:0;" }),
        Value::Number(n) => match n.as_i64() {
            Some(i) => {
                let _ = write!(out, "i:{i};");
            }
            None => {
                let f = n.as_f64().unwrap_or_default();
                let _ = write!(out, "d:{};", float(f));
            }
        },
        Value::String(s) => string(out, s),
        Value::Array(items) => {
            let _ = write!(out, "a:{}:{{", items.len());
            for (i, item) in items.iter().enumerate() {
                let _ = write!(out, "i:{i};");
                write(out, item);
            }
            out.push('}');
        }
        Value::Object(map) => {
            let _ = write!(out, "a:{}:{{", map.len());
            for (key, item) in map {
                // A decimal integer key such as "5" is the integer key 5 in PHP.
                match key.parse::<i64>() {
                    Ok(i) if i.to_string() == *key => {
                        let _ = write!(out, "i:{i};");
                    }
                    _ => string(out, key),
                }
                write(out, item);
            }
            out.push('}');
        }
    }
}

fn string(out: &mut String, s: &str) {
    let _ = write!(out, "s:{}:\"{s}\";", s.len());
}

/// PHP writes floats with up to 17 significant digits, and whole ones as `1.0`... in
/// `var_export`; `serialize` writes `1`. Rust's shortest round-trip form matches it.
fn float(f: f64) -> String {
    if f.is_finite() {
        let s = format!("{f}");
        s.strip_suffix(".0").map(str::to_owned).unwrap_or(s)
    } else if f.is_nan() {
        "NAN".into()
    } else if f > 0.0 {
        "INF".into()
    } else {
        "-INF".into()
    }
}

/// A value read by [`unserialize`]: PHP's types, with objects kept apart from arrays.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Php {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    /// An array, in its order, with each key as PHP wrote it.
    Array(Vec<(Php, Php)>),
    /// An object's class and its properties, without PHP's visibility markers.
    Object(String, Vec<(String, Php)>),
    /// An enum case's name.
    Enum(String),
}

impl Php {
    pub(crate) fn property(&self, name: &str) -> Option<&Php> {
        match self {
            Php::Object(_, properties) => properties.iter().find(|(n, _)| n == name).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The value as JSON, as a Rust job's fields read it: a model (a
    /// `ModelIdentifier`, from `SerializesModels`) becomes its ID, as Laravel
    /// for Rust stores model fields; a Carbon date becomes RFC 3339; an enum
    /// its case name; other objects their properties.
    pub(crate) fn to_json(&self) -> Value {
        match self {
            Php::Null => Value::Null,
            Php::Bool(b) => Value::Bool(*b),
            Php::Int(i) => Value::from(*i),
            Php::Float(f) => Number::from_f64(*f).map_or(Value::Null, Value::Number),
            Php::String(s) | Php::Enum(s) => Value::String(s.clone()),
            Php::Array(items) => {
                let list = items.iter().enumerate().all(|(i, (key, _))| *key == Php::Int(i as i64));
                if list {
                    Value::Array(items.iter().map(|(_, v)| v.to_json()).collect())
                } else {
                    Value::Object(items.iter().map(|(k, v)| (k.key(), v.to_json())).collect())
                }
            }
            Php::Object(class, properties) => {
                if class == r"Illuminate\Contracts\Database\ModelIdentifier" {
                    return self.property("id").map_or(Value::Null, Php::to_json);
                }
                if let (Some(Php::String(date)), timezone) = (self.property("date"), self.property("timezone"))
                    && let Some(date) = rfc3339(date, timezone)
                {
                    return Value::String(date);
                }
                Value::Object(
                    properties
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_json()))
                        .collect::<Map<_, _>>(),
                )
            }
        }
    }

    fn key(&self) -> String {
        match self {
            Php::Int(i) => i.to_string(),
            Php::String(s) => s.clone(),
            other => format!("{other:?}"),
        }
    }
}

/// A Carbon date's `date` ("2026-12-11 10:12:14.214653") in RFC 3339, when its
/// timezone is UTC or an offset; other zones keep their local time with no offset.
fn rfc3339(date: &str, timezone: Option<&Php>) -> Option<String> {
    let (day, time) = date.split_once(' ')?;
    if day.len() != 10 || time.len() < 8 {
        return None;
    }
    let offset = match timezone {
        Some(Php::String(zone)) if zone == "UTC" || zone == "Z" || zone == "+00:00" => "Z".to_owned(),
        Some(Php::String(zone)) if zone.starts_with(['+', '-']) && zone.len() == 6 => zone.clone(),
        _ => "Z".to_owned(),
    };
    Some(format!("{day}T{time}{offset}"))
}

/// Reads a value in PHP's `serialize()` format: null, booleans, integers,
/// floats, strings, arrays, objects and enums.
pub(crate) fn unserialize(data: &str) -> Result<Php, String> {
    let mut parser = Parser {
        data: data.as_bytes(),
        pos: 0,
    };
    let value = parser.value()?;
    if parser.pos != data.len() {
        return Err(parser.fail("trailing data"));
    }
    Ok(value)
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn value(&mut self) -> Result<Php, String> {
        let kind = *self.data.get(self.pos).ok_or_else(|| self.fail("unexpected end"))?;
        match kind {
            b'N' => self.expect("N;").map(|()| Php::Null),
            b'b' => {
                self.pos += 2;
                Ok(Php::Bool(self.until(b';')? == "1"))
            }
            b'i' => {
                self.pos += 2;
                let raw = self.until(b';')?;
                raw.parse().map(Php::Int).map_err(|_| self.fail("bad integer"))
            }
            b'd' => {
                self.pos += 2;
                let raw = self.until(b';')?;
                let f = match raw.as_str() {
                    "INF" => f64::INFINITY,
                    "-INF" => f64::NEG_INFINITY,
                    "NAN" => f64::NAN,
                    raw => raw.parse().map_err(|_| self.fail("bad float"))?,
                };
                Ok(Php::Float(f))
            }
            b's' => {
                self.pos += 2;
                let s = self.length_prefixed()?;
                self.expect(";")?;
                Ok(Php::String(s))
            }
            b'a' => {
                self.pos += 2;
                self.array().map(Php::Array)
            }
            b'E' => {
                self.pos += 2;
                let s = self.length_prefixed()?;
                self.expect(";")?;
                Ok(Php::Enum(
                    s.split_once(':').map_or(s.clone(), |(_, case)| case.to_owned()),
                ))
            }
            b'O' => {
                self.pos += 2;
                let class = self.length_prefixed()?;
                self.expect(":")?;
                let properties = self
                    .array()?
                    .into_iter()
                    .map(|(name, value)| (property_name(&name.key()).to_owned(), value))
                    .collect();
                Ok(Php::Object(class, properties))
            }
            other => Err(self.fail(&format!("unsupported type {:?}", other as char))),
        }
    }

    /// Reads `n:{key;value...}` after an array's `a:` prefix.
    fn array(&mut self) -> Result<Vec<(Php, Php)>, String> {
        let n: usize = self.until(b':')?.parse().map_err(|_| self.fail("bad array length"))?;
        self.expect("{")?;
        let mut items = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            let key = self.value()?;
            let value = self.value()?;
            items.push((key, value));
        }
        self.expect("}")?;
        Ok(items)
    }

    /// Reads `len:"bytes"`.
    fn length_prefixed(&mut self) -> Result<String, String> {
        let n: usize = self.until(b':')?.parse().map_err(|_| self.fail("bad string length"))?;
        let start = self.pos + 1;
        let end = start + n;
        if self.data.get(self.pos) != Some(&b'"') || self.data.get(end) != Some(&b'"') {
            return Err(self.fail("bad string"));
        }
        let s = String::from_utf8_lossy(&self.data[start..end]).into_owned();
        self.pos = end + 1;
        Ok(s)
    }

    fn until(&mut self, byte: u8) -> Result<String, String> {
        let rest = &self.data[self.pos..];
        let end = rest
            .iter()
            .position(|b| *b == byte)
            .ok_or_else(|| self.fail("unexpected end"))?;
        let s = String::from_utf8_lossy(&rest[..end]).into_owned();
        self.pos += end + 1;
        Ok(s)
    }

    fn expect(&mut self, s: &str) -> Result<(), String> {
        if !self.data[self.pos..].starts_with(s.as_bytes()) {
            return Err(self.fail(&format!("expected {s}")));
        }
        self.pos += s.len();
        Ok(())
    }

    fn fail(&self, message: &str) -> String {
        format!("can't unserialize the PHP value at offset {}: {message}", self.pos)
    }
}

/// Drops the `\0*\0` (protected) or `\0Class\0` (private) prefix PHP puts on property names.
fn property_name(name: &str) -> &str {
    match name
        .strip_prefix('\0')
        .and_then(|rest| rest.find('\0').map(|i| &rest[i + 1..]))
    {
        Some(name) => name,
        None => name,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn json_round_trips_through_php_serialize() {
        let value = json!({"name": "Ada", "5": [1, 2.5, true, null], "nested": {"é": "ü"}});
        let php = serialize(&value);
        assert_eq!(
            php,
            r#"a:3:{s:4:"name";s:3:"Ada";i:5;a:4:{i:0;i:1;i:1;d:2.5;i:2;b:1;i:3;N;}s:6:"nested";a:1:{s:2:"é";s:2:"ü";}}"#
        );
        assert_eq!(unserialize(&php).unwrap().to_json(), value);
    }

    #[test]
    fn a_queued_job_reads_as_its_properties() {
        // serialize(new ThankSigner($entry)) with SerializesModels, plus a Carbon date and a private property.
        let job = concat!(
            r#"O:20:"App\Jobs\ThankSigner":3:{s:5:"entry";O:45:"Illuminate\Contracts\Database\ModelIdentifier":2:{s:5:"class";s:16:"App\Models\Entry";s:2:"id";i:7;}"#,
            r#"s:2:"at";O:13:"Carbon\Carbon":3:{s:4:"date";s:26:"2026-12-11 10:12:14.214653";s:13:"timezone_type";i:3;s:8:"timezone";s:3:"UTC";}"#,
            "s:10:\"\0App\\X\0tag\";E:13:\"App\\Tone:Warm\";}"
        );
        let value = unserialize(job).unwrap();
        assert_eq!(
            value.to_json(),
            json!({"entry": 7, "at": "2026-12-11T10:12:14.214653Z", "tag": "Warm"})
        );
    }

    #[test]
    fn strings_count_bytes() {
        // "héllo" is 6 bytes in UTF-8, as PHP counts it.
        assert_eq!(unserialize(r#"s:6:"héllo";"#), Ok(Php::String("héllo".into())));
        assert!(unserialize(r#"s:5:"héllo";"#).is_err());
    }
}
