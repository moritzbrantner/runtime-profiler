//! Reads JSON numbers exactly, from their text.
//!
//! `serde_json` can do this itself with its features `arbitrary_precision` and `float_roundtrip`, but
//! Cargo switches a feature on for every crate of a dependent's build. There the first breaks decimal
//! numbers in internally tagged, untagged and flattened types, and either changes what other code reads.
//! `tests/dependency_features.rs` keeps both out of this crate.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{Error as _, Unexpected};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

/// Nesting `serde_json` accepts before it reports a recursion limit.
const MAX_DEPTH: usize = 127;

/// A JSON number as its text, with the exponent written as `e+N` or `e-N`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Number(String);

impl Number {
    /// `None` when `text`, a JSON value, is not a number.
    fn from_value_text(text: &str) -> Option<Self> {
        if !text.starts_with(|first: char| first == '-' || first.is_ascii_digit()) {
            return None;
        }
        Some(Self(match text.split_once(['e', 'E']) {
            None => text.to_owned(),
            Some((coefficient, exponent)) if exponent.starts_with(['+', '-']) => {
                format!("{coefficient}e{exponent}")
            }
            Some((coefficient, exponent)) => format!("{coefficient}e+{exponent}"),
        }))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn as_i64(&self) -> Option<i64> {
        self.0.parse().ok()
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        self.0.parse().ok()
    }

    /// The nearest `f64`; `None` beyond its range.
    pub(crate) fn as_f64(&self) -> Option<f64> {
        self.0.parse().ok().filter(|value: &f64| value.is_finite())
    }
}

impl fmt::Display for Number {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for Number {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RawValue::from_string(self.0.clone())
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Number {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Self::from_value_text(raw.get()).ok_or_else(|| wrong_type(raw.get(), "a JSON number"))
    }
}

/// `#[serde(deserialize_with = "crate::json::exact_f64")]` for a decimal number: the nearest `f64`.
/// Its type must not be inside an internally tagged, untagged or flattened one, which keep no text.
pub(crate) fn exact_f64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    Number::from_value_text(raw.get())
        .ok_or_else(|| wrong_type(raw.get(), "f64"))?
        .as_f64()
        .ok_or_else(|| D::Error::custom("number out of range"))
}

/// [`exact_f64`] for a list.
pub(crate) fn exact_f64s<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f64>, D::Error> {
    #[derive(Deserialize)]
    struct Exact(#[serde(deserialize_with = "exact_f64")] f64);
    Ok(Vec::<Exact>::deserialize(deserializer)?
        .into_iter()
        .map(|value| value.0)
        .collect())
}

fn wrong_type<E: serde::de::Error>(text: &str, expected: &'static str) -> E {
    let string: String;
    let found = match text.as_bytes().first() {
        Some(b'"') => {
            string = serde_json::from_str(text).unwrap_or_default();
            Unexpected::Str(&string)
        }
        Some(b'{') => Unexpected::Map,
        Some(b'[') => Unexpected::Seq,
        Some(b't') => Unexpected::Bool(true),
        Some(b'f') => Unexpected::Bool(false),
        Some(b'n') => Unexpected::Other("null"),
        _ => Unexpected::Other("number"),
    };
    E::invalid_type(found, &expected)
}

/// A JSON document of any shape. Of an object's repeated keys the last one counts.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum Value {
    #[default]
    Null,
    Bool,
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl Value {
    fn parse(text: &str, depth: usize) -> serde_json::Result<Self> {
        let nested = || {
            if depth < MAX_DEPTH {
                Ok(depth + 1)
            } else {
                Err(serde_json::Error::custom("recursion limit exceeded"))
            }
        };
        if let Some(number) = Number::from_value_text(text) {
            return Ok(Self::Number(number));
        }
        Ok(match text.as_bytes().first() {
            Some(b'"') => Self::String(serde_json::from_str(text)?),
            Some(b'[') => {
                let depth = nested()?;
                let items: Vec<&RawValue> = serde_json::from_str(text)?;
                let items = items.into_iter().map(|item| Self::parse(item.get(), depth));
                Self::Array(items.collect::<Result<_, _>>()?)
            }
            Some(b'{') => {
                let depth = nested()?;
                // Every value is read, also one that a later key of the same name replaces.
                let fields: Fields<'_> = serde_json::from_str(text)?;
                let fields = fields.0.into_iter();
                let fields = fields.map(|(key, value)| Ok((key, Self::parse(value.get(), depth)?)));
                Self::Object(fields.collect::<serde_json::Result<_>>()?)
            }
            Some(b't' | b'f') => Self::Bool,
            _ => Self::Null,
        })
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(fields) => fields.get(key),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn as_number(&self) -> Option<&Number> {
        match self {
            Self::Number(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Self::parse(raw.get(), 0).map_err(|error| {
            // The position is one inside a part of the document.
            let error = error.to_string();
            D::Error::custom(error.split(" at line ").next().unwrap_or_default())
        })
    }
}

/// An object's fields in their order, repeated keys included.
struct Fields<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Fields<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Vec<(String, &'de RawValue)>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut fields = Vec::new();
                while let Some(field) = map.next_entry()? {
                    fields.push(field);
                }
                Ok(fields)
            }
        }
        deserializer.deserialize_map(Visitor).map(Fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECIMALS: [&str; 8] = [
        "0",
        "-0.0",
        "12.5",
        "1e-7",
        "3.5E2",
        "123.45600000000002",
        "2.2250738585072014e-308",
        "179769313486231570000000000000000000000.5",
    ];

    #[derive(Debug, Deserialize)]
    struct Record {
        #[serde(deserialize_with = "exact_f64")]
        one: f64,
        #[serde(deserialize_with = "exact_f64s")]
        many: Vec<f64>,
    }

    fn record(number: &str) -> serde_json::Result<Record> {
        serde_json::from_str(&format!(r#"{{"one": {number}, "many": [{number} , 1]}}"#))
    }

    #[test]
    fn decimals_are_the_nearest_f64() {
        for text in DECIMALS {
            let expected = text.parse::<f64>().unwrap().to_bits();
            let record = record(text).unwrap();
            assert_eq!(record.one.to_bits(), expected, "{text}");
            assert_eq!(record.many[0].to_bits(), expected, "{text}");
        }
    }

    #[test]
    fn what_is_written_is_read_back_exactly() {
        // The default parser misses some of these by one unit in the last place.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..20_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let value = (state >> 11) as f64 / 8_796_093_022_208.0;
            let text = serde_json::to_string(&value).unwrap();
            assert_eq!(
                record(&text).unwrap().one.to_bits(),
                value.to_bits(),
                "{text}"
            );
        }
    }

    #[test]
    fn other_values_are_refused_with_serde_jsons_words() {
        for text in [
            "\"1\"", "null", "true", "[1]", "{}", "1e999", "01", "1.", "+1", "NaN",
        ] {
            #[derive(Debug, Deserialize)]
            struct Plain {
                #[allow(dead_code)]
                one: f64,
            }
            let error = record(text).unwrap_err().to_string();
            let plain = serde_json::from_str::<Plain>(&format!(r#"{{"one": {text}, "many": []}}"#));
            let plain = plain.unwrap_err().to_string();
            let message = |error: &str| error.split(" at line ").next().unwrap().to_owned();
            if text != "null" && text != "+1" && text != "NaN" {
                assert_eq!(message(&error), message(&plain), "{text}");
            }
        }
    }

    #[test]
    fn documents_keep_each_numbers_text() {
        let text = r#"{"a": [1, -0, 18446744073709551616, 1E3, 1e-3, 1e999, 0.10, "x\n", null, true],
            "b": 1, "b": {"c": 2.5}}"#;
        let document: Value = serde_json::from_str(text).unwrap();
        let numbers: Vec<_> = document
            .get("a")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_number)
            .map(Number::as_str)
            .collect();
        assert_eq!(
            numbers,
            [
                "1",
                "-0",
                "18446744073709551616",
                "1e+3",
                "1e-3",
                "1e+999",
                "0.10"
            ]
        );
        let nested = document
            .get("b")
            .and_then(|b| b.get("c"))
            .and_then(Value::as_number)
            .unwrap();
        assert_eq!(
            (nested.as_u64(), nested.as_i64(), nested.as_f64()),
            (None, None, Some(2.5))
        );
    }

    #[test]
    fn nesting_is_bounded_as_in_serde_json() {
        for depth in [126, 127, 128, 100_000] {
            let text = "[".repeat(depth) + &"]".repeat(depth);
            let plain = serde_json::from_str::<serde_json::Value>(&text).is_ok();
            assert_eq!(
                serde_json::from_str::<Value>(&text).is_ok(),
                plain,
                "{depth}"
            );
        }
    }
}
