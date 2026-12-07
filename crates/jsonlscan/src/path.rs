//! Field paths: where a value sits inside a JSON line.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::ser::{SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};

use crate::error::SpecError;

/// One step of a [`FieldPath`]: an object key or an array index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Segment {
    /// A key of an object.
    Key(String),
    /// A position in an array (0-based).
    Index(usize),
}

/// The location of a value inside a JSON document, e.g. `message.usage.input_tokens`.
///
/// The string form separates keys with `.` and writes array positions as `[n]`:
/// `message.content[0].text`. A `\` makes the next character part of the key, so
/// `a\.b` is the single key `a.b`. The list form (`["message", "content", 0, "text"]`)
/// takes any key as is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldPath {
    segments: Vec<Segment>,
}

impl FieldPath {
    /// A path from its segments.
    ///
    /// # Errors
    /// When `segments` is empty.
    pub fn new(segments: Vec<Segment>) -> Result<Self, SpecError> {
        if segments.is_empty() {
            return Err(SpecError::new("a field path needs at least one segment"));
        }
        Ok(Self { segments })
    }

    /// The segments, outermost first.
    #[must_use]
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// The last key of the path, if the path has one.
    #[must_use]
    pub fn last_key(&self) -> Option<&str> {
        self.segments.iter().rev().find_map(|s| match s {
            Segment::Key(k) => Some(k.as_str()),
            Segment::Index(_) => None,
        })
    }

    /// Parse the string form.
    ///
    /// # Errors
    /// On an empty path or segment, an unclosed or non-numeric `[...]`, or a trailing `\`.
    pub fn parse(text: &str) -> Result<Self, SpecError> {
        let err = |msg: &str| SpecError::new(format!("invalid field path {text:?}: {msg}"));
        let mut segments = Vec::new();
        let mut key = String::new();
        // Whether the current key has started (an empty key is allowed after an escape only
        // if it got a character): tracks `a..b` and leading/trailing dots.
        let mut key_started = false;
        let mut chars = text.chars().peekable();
        // Whether the previous segment was an index (`a[0].b`: the dot after `]` is fine).
        let mut after_index = false;
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    let next = chars.next().ok_or_else(|| err("trailing backslash"))?;
                    key.push(next);
                    key_started = true;
                    after_index = false;
                }
                '.' => {
                    if key_started {
                        segments.push(Segment::Key(std::mem::take(&mut key)));
                        key_started = false;
                    } else if !after_index {
                        return Err(err("empty key"));
                    }
                    after_index = false;
                    match chars.peek() {
                        None => return Err(err("trailing dot")),
                        Some('[') => return Err(err("empty key")),
                        Some(_) => {}
                    }
                }
                '[' => {
                    if key_started {
                        segments.push(Segment::Key(std::mem::take(&mut key)));
                        key_started = false;
                    } else if segments.is_empty() {
                        return Err(err("an index needs a key before it"));
                    }
                    let mut digits = String::new();
                    loop {
                        match chars.next() {
                            Some(']') => break,
                            Some(d) if d.is_ascii_digit() => digits.push(d),
                            Some(_) => return Err(err("an index must be a non-negative integer")),
                            None => return Err(err("unclosed '['")),
                        }
                    }
                    let index = digits
                        .parse::<usize>()
                        .map_err(|_| err("empty or too large index"))?;
                    segments.push(Segment::Index(index));
                    after_index = true;
                    if let Some(&next) = chars.peek()
                        && next != '.'
                        && next != '['
                    {
                        return Err(err("expected '.' or '[' after ']'"));
                    }
                }
                ']' => return Err(err("unmatched ']'")),
                other => {
                    key.push(other);
                    key_started = true;
                    after_index = false;
                }
            }
        }
        if key_started {
            segments.push(Segment::Key(key));
        }
        if segments.is_empty() {
            return Err(err("empty path"));
        }
        Ok(Self { segments })
    }
}

impl FromStr for FieldPath {
    type Err = SpecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl From<&str> for FieldPath {
    /// Parse a path known to be valid.
    ///
    /// # Panics
    /// When `text` is not a valid path; use [`FieldPath::parse`] for untrusted input.
    fn from(text: &str) -> Self {
        match Self::parse(text) {
            Ok(path) => path,
            Err(e) => panic!("{e}"),
        }
    }
}

impl fmt::Display for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, segment) in self.segments.iter().enumerate() {
            match segment {
                Segment::Key(key) => {
                    if i > 0 {
                        f.write_str(".")?;
                    }
                    for c in key.chars() {
                        if matches!(c, '.' | '[' | ']' | '\\') {
                            f.write_str("\\")?;
                        }
                        write!(f, "{c}")?;
                    }
                }
                Segment::Index(index) => write!(f, "[{index}]")?,
            }
        }
        Ok(())
    }
}

impl Serialize for FieldPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The list form round-trips every key, including empty ones.
        let mut seq = serializer.serialize_seq(Some(self.segments.len()))?;
        for segment in &self.segments {
            match segment {
                Segment::Key(key) => seq.serialize_element(key)?,
                Segment::Index(index) => seq.serialize_element(index)?,
            }
        }
        seq.end()
    }
}

/// One element of the list form.
#[derive(Deserialize)]
#[serde(untagged)]
enum SegmentRepr {
    Key(String),
    Index(usize),
}

impl<'de> Deserialize<'de> for FieldPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PathVisitor;

        impl<'de> Visitor<'de> for PathVisitor {
            type Value = FieldPath;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a field path: a string like \"a.b[0]\" or a list of keys and indices")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<FieldPath, E> {
                FieldPath::parse(v).map_err(E::custom)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<FieldPath, A::Error> {
                let mut segments = Vec::new();
                while let Some(item) = seq.next_element::<SegmentRepr>()? {
                    segments.push(match item {
                        SegmentRepr::Key(key) => Segment::Key(key),
                        SegmentRepr::Index(index) => Segment::Index(index),
                    });
                }
                FieldPath::new(segments).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(PathVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(path: &FieldPath) -> Vec<String> {
        path.segments()
            .iter()
            .map(|s| match s {
                Segment::Key(k) => format!("k:{k}"),
                Segment::Index(i) => format!("i:{i}"),
            })
            .collect()
    }

    #[test]
    fn parses_dotted_keys_and_indices() {
        let path = FieldPath::parse("message.content[0].text").unwrap();
        assert_eq!(keys(&path), ["k:message", "k:content", "i:0", "k:text"]);
        let path = FieldPath::parse("a[1][2]").unwrap();
        assert_eq!(keys(&path), ["k:a", "i:1", "i:2"]);
    }

    #[test]
    fn backslash_escapes_separators() {
        let path = FieldPath::parse(r"a\.b.c\[x\]").unwrap();
        assert_eq!(keys(&path), ["k:a.b", "k:c[x]"]);
        assert_eq!(path.to_string(), r"a\.b.c\[x\]");
        assert_eq!(FieldPath::parse(&path.to_string()).unwrap(), path);
    }

    #[test]
    fn rejects_malformed_paths() {
        for bad in [
            "", ".a", "a.", "a..b", "[0]", "a[", "a[x]", "a[]", "a]", "a[0]b", "a\\", "a.[0]",
            "a[0].[1]",
        ] {
            assert!(FieldPath::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn list_form_keeps_any_key() {
        let path: FieldPath = serde_json::from_str(r#"["a.b", 0, ""]"#).unwrap();
        assert_eq!(keys(&path), ["k:a.b", "i:0", "k:"]);
        assert_eq!(serde_json::to_string(&path).unwrap(), r#"["a.b",0,""]"#);
        assert!(serde_json::from_str::<FieldPath>("[]").is_err());
    }

    #[test]
    fn last_key_skips_indices() {
        assert_eq!(FieldPath::parse("a.b[0]").unwrap().last_key(), Some("b"));
    }
}
