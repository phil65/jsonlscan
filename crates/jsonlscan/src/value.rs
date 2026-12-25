//! Values read from lines and the order between them.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sonic_rs::{JsonType, JsonValueTrait, LazyValue};

use crate::error::SpecError;

/// A value in a result: a JSON scalar, or an array or object kept as its JSON text.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// JSON `null`.
    Null,
    /// `true` / `false`.
    Bool(bool),
    /// An integer that fits `i64`.
    Int(i64),
    /// An integer above `i64::MAX` that fits `u64`.
    UInt(u64),
    /// Any other number.
    Float(f64),
    /// A string (unescaped).
    String(String),
    /// An array or object, as the JSON text it has in the line.
    Json(String),
    /// The values of a `distinct` aggregate.
    List(Vec<Value>),
}

impl Value {
    /// The value as a `serde_json::Value` (arrays and objects parsed).
    ///
    /// A non-finite float (only possible as a sum of huge numbers) becomes `null`.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::Int(i) => serde_json::Value::from(*i),
            Self::UInt(u) => serde_json::Value::from(*u),
            Self::Float(f) => serde_json::Number::from_f64(*f)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            Self::String(s) => serde_json::Value::String(s.clone()),
            Self::Json(text) => deserialize_json_text(text, PhantomData::<serde_json::Value>)
                .unwrap_or(serde_json::Value::Null),
            Self::List(items) => {
                serde_json::Value::Array(items.iter().map(Self::to_json).collect())
            }
        }
    }

    /// A value from a `serde_json::Value`; arrays and objects keep their JSON text.
    #[must_use]
    pub fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else if let Some(u) = n.as_u64() {
                    Self::UInt(u)
                } else {
                    Self::Float(n.as_f64().unwrap_or(f64::NAN))
                }
            }
            serde_json::Value::String(s) => Self::String(s.clone()),
            other => Self::Json(other.to_string()),
        }
    }

    /// Whether this is an array or object.
    #[must_use]
    pub fn is_json(&self) -> bool {
        matches!(self, Self::Json(_) | Self::List(_))
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(deserializer).map(|v| Self::from_json(&v))
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::String(s.to_owned())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}

impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Self::Int(i)
    }
}

impl From<u64> for Value {
    fn from(u: u64) -> Self {
        i64::try_from(u).map_or(Self::UInt(u), Self::Int)
    }
}

impl From<f64> for Value {
    fn from(f: f64) -> Self {
        Self::Float(f)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

/// The JSON type of a value, for [`crate::Predicate::IsType`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    /// `null`
    Null,
    /// `true` / `false`
    Boolean,
    /// Any number.
    Number,
    /// A string.
    String,
    /// An array.
    Array,
    /// An object.
    Object,
}

/// A value borrowed from a line while it is evaluated.
#[derive(Debug, Clone)]
pub(crate) enum ValRef<'a> {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(Cow<'a, str>),
    /// An array or object: its JSON text.
    Json(&'a str),
}

/// Parse a JSON number's text: an integer when it is written as one and fits.
pub(crate) fn parse_number(raw: &str) -> Option<ValRef<'static>> {
    if !raw.bytes().any(|b| matches!(b, b'.' | b'e' | b'E')) {
        if let Ok(i) = raw.parse::<i64>() {
            return Some(ValRef::Int(i));
        }
        if let Ok(u) = raw.parse::<u64>() {
            return Some(ValRef::UInt(u));
        }
    }
    raw.parse::<f64>().ok().map(ValRef::Float)
}

/// Unescape a JSON string literal (with quotes), replacing lone UTF-16 surrogates with U+FFFD.
fn unescape_raw_string(raw: &str) -> Option<String> {
    let mut de = sonic_rs::Deserializer::from_str(raw).utf8_lossy();
    let s = String::deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(s)
}

fn unescape_string<'a>(lazy: &'a LazyValue<'_>) -> Option<Cow<'a, str>> {
    if let Some(s) = lazy.as_str() {
        return Some(Cow::Borrowed(s));
    }
    // Fast path rejects lone UTF-16 surrogate escapes (e.g. `"\ud83d"`): decode them lossily.
    unescape_raw_string(lazy.as_raw_str()).map(Cow::Owned)
}

/// Maximum nesting depth when parsing an array or object from [`Value::Json`].
const MAX_JSON_DEPTH: usize = 512;

#[derive(Debug)]
struct JsonError(String);

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JsonError {}

impl de::Error for JsonError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

/// A serde deserializer for JSON text already kept in [`Value::Json`]: handles lone UTF-16
/// surrogates (as U+FFFD), exact numbers (including out-of-range floats as infinity), and
/// nesting up to [`MAX_JSON_DEPTH`].
struct JsonDeserializer<'de> {
    text: &'de str,
    bytes: &'de [u8],
    pos: usize,
    depth: usize,
}

impl<'de> JsonDeserializer<'de> {
    fn skip_ws(&mut self) {
        while let Some(b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_string(&mut self) -> Result<Cow<'de, str>, JsonError> {
        if self.peek() != Some(b'"') {
            return Err(JsonError("expected '\"'".to_owned()));
        }
        let quote_start = self.pos;
        self.pos += 1;
        let content_start = self.pos;
        let mut has_escape = false;
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'"' => {
                    let content_end = self.pos;
                    self.pos += 1;
                    return if has_escape {
                        unescape_raw_string(&self.text[quote_start..self.pos])
                            .map(Cow::Owned)
                            .ok_or_else(|| JsonError("invalid string escape".to_owned()))
                    } else {
                        Ok(Cow::Borrowed(&self.text[content_start..content_end]))
                    };
                }
                b'\\' => {
                    has_escape = true;
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        return Err(JsonError("unterminated escape".to_owned()));
                    }
                    self.pos += 1;
                }
                0..=0x1f => return Err(JsonError("control character in string".to_owned())),
                _ => self.pos += 1,
            }
        }
        Err(JsonError("unterminated string".to_owned()))
    }

    fn parse_number(&mut self) -> Result<ValRef<'static>, JsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(JsonError("leading zero in number".to_owned()));
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(JsonError("invalid number".to_owned())),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError("missing fraction digits".to_owned()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError("missing exponent digits".to_owned()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        parse_number(&self.text[start..self.pos])
            .ok_or_else(|| JsonError("invalid number".to_owned()))
    }
}

struct JsonSeq<'a, 'de> {
    de: &'a mut JsonDeserializer<'de>,
    first: bool,
}

impl<'de> SeqAccess<'de> for JsonSeq<'_, 'de> {
    type Error = JsonError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, JsonError> {
        self.de.skip_ws();
        if self.first {
            if self.de.peek() == Some(b']') {
                self.de.pos += 1;
                return Ok(None);
            }
            self.first = false;
        } else {
            match self.de.peek() {
                Some(b']') => {
                    self.de.pos += 1;
                    return Ok(None);
                }
                Some(b',') => self.de.pos += 1,
                _ => return Err(JsonError("expected ',' or ']'".to_owned())),
            }
        }
        seed.deserialize(&mut *self.de).map(Some)
    }
}

struct JsonMap<'a, 'de> {
    de: &'a mut JsonDeserializer<'de>,
    first: bool,
}

impl<'de> MapAccess<'de> for JsonMap<'_, 'de> {
    type Error = JsonError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, JsonError> {
        self.de.skip_ws();
        if self.first {
            if self.de.peek() == Some(b'}') {
                self.de.pos += 1;
                return Ok(None);
            }
            self.first = false;
        } else {
            match self.de.peek() {
                Some(b'}') => {
                    self.de.pos += 1;
                    return Ok(None);
                }
                Some(b',') => {
                    self.de.pos += 1;
                    self.de.skip_ws();
                }
                _ => return Err(JsonError("expected ',' or '}'".to_owned())),
            }
        }
        if self.de.peek() != Some(b'"') {
            return Err(JsonError("expected object key".to_owned()));
        }
        seed.deserialize(&mut *self.de).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, JsonError> {
        self.de.skip_ws();
        if self.de.peek() != Some(b':') {
            return Err(JsonError("expected ':'".to_owned()));
        }
        self.de.pos += 1;
        seed.deserialize(&mut *self.de)
    }
}

impl<'de> Deserializer<'de> for &mut JsonDeserializer<'de> {
    type Error = JsonError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, JsonError> {
        self.skip_ws();
        match self.peek() {
            Some(b'n') => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    visitor.visit_unit()
                } else {
                    Err(JsonError("invalid literal".to_owned()))
                }
            }
            Some(b't') => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    visitor.visit_bool(true)
                } else {
                    Err(JsonError("invalid literal".to_owned()))
                }
            }
            Some(b'f') => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    visitor.visit_bool(false)
                } else {
                    Err(JsonError("invalid literal".to_owned()))
                }
            }
            Some(b'"') => match self.parse_string()? {
                Cow::Borrowed(s) => visitor.visit_borrowed_str(s),
                Cow::Owned(s) => visitor.visit_string(s),
            },
            Some(b'-' | b'0'..=b'9') => match self.parse_number()? {
                ValRef::Int(i) => visitor.visit_i64(i),
                ValRef::UInt(u) => visitor.visit_u64(u),
                ValRef::Float(f) => visitor.visit_f64(f),
                _ => unreachable!("parse_number returns a number"),
            },
            Some(b'[') => {
                if self.depth >= MAX_JSON_DEPTH {
                    return Err(JsonError("JSON nesting limit exceeded".to_owned()));
                }
                self.pos += 1;
                self.depth += 1;
                let result = visitor.visit_seq(JsonSeq {
                    de: self,
                    first: true,
                });
                self.depth -= 1;
                result
            }
            Some(b'{') => {
                if self.depth >= MAX_JSON_DEPTH {
                    return Err(JsonError("JSON nesting limit exceeded".to_owned()));
                }
                self.pos += 1;
                self.depth += 1;
                let result = visitor.visit_map(JsonMap {
                    de: self,
                    first: true,
                });
                self.depth -= 1;
                result
            }
            _ => Err(JsonError("unexpected token".to_owned())),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

/// Deserialize JSON text (from [`Value::Json`]) with lossy UTF-16 surrogates, exact numbers
/// (including out-of-range floats as infinity) and a nesting limit of 512.
///
/// # Errors
/// When the text is not valid JSON or exceeds the nesting limit.
#[doc(hidden)]
pub fn deserialize_json_text<'de, S: DeserializeSeed<'de>>(
    text: &'de str,
    seed: S,
) -> Result<S::Value, SpecError> {
    let mut de = JsonDeserializer {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let value = seed.deserialize(&mut de).map_err(|e| SpecError::new(e.0))?;
    de.skip_ws();
    if de.pos != de.bytes.len() {
        return Err(SpecError::new("trailing characters in JSON value"));
    }
    Ok(value)
}

impl<'a> ValRef<'a> {
    /// The value a lazily parsed field holds. `None` for text sonic-rs accepted while skipping
    /// that isn't a valid value (e.g. a malformed `\u` escape).
    pub(crate) fn from_lazy(lazy: &'a LazyValue<'_>) -> Option<Self> {
        Some(match lazy.get_type() {
            JsonType::Null => Self::Null,
            JsonType::Boolean => Self::Bool(lazy.as_bool()?),
            JsonType::Number => parse_number(lazy.as_raw_str())?,
            JsonType::String => Self::Str(unescape_string(lazy)?),
            JsonType::Array | JsonType::Object => Self::Json(lazy.as_raw_str()),
        })
    }

    pub(crate) fn value_type(&self) -> ValueType {
        match self {
            Self::Null => ValueType::Null,
            Self::Bool(_) => ValueType::Boolean,
            Self::Int(_) | Self::UInt(_) | Self::Float(_) => ValueType::Number,
            Self::Str(_) => ValueType::String,
            Self::Json(text) => {
                if text.starts_with('[') {
                    ValueType::Array
                } else {
                    ValueType::Object
                }
            }
        }
    }

    pub(crate) fn to_owned(&self) -> Val {
        match self {
            Self::Null => Val::Null,
            Self::Bool(b) => Val::Bool(*b),
            Self::Int(i) => Val::Int(*i),
            Self::UInt(u) => Val::UInt(*u),
            Self::Float(f) => Val::Float(*f),
            Self::Str(s) => Val::Str(s.as_ref().into()),
            Self::Json(text) => Val::Json((*text).into()),
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// A value owned by a result: a row cell, a group key or an aggregate's state.
#[derive(Debug, Clone)]
pub(crate) enum Val {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(Box<str>),
    Json(Box<str>),
}

impl Val {
    pub(crate) fn as_ref(&self) -> ValRef<'_> {
        match self {
            Self::Null => ValRef::Null,
            Self::Bool(b) => ValRef::Bool(*b),
            Self::Int(i) => ValRef::Int(*i),
            Self::UInt(u) => ValRef::UInt(*u),
            Self::Float(f) => ValRef::Float(*f),
            Self::Str(s) => ValRef::Str(Cow::Borrowed(s)),
            Self::Json(text) => ValRef::Json(text),
        }
    }

    /// The public value.
    pub(crate) fn into_value(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(b),
            Self::Int(i) => Value::Int(i),
            Self::UInt(u) => Value::UInt(u),
            Self::Float(f) => Value::Float(f),
            Self::Str(s) => Value::String(s.into()),
            Self::Json(text) => Value::Json(text.into()),
        }
    }

    pub(crate) fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Int(i) => Self::Int(*i),
            // Only values above i64::MAX are UInt inside, as when parsed from a line.
            Value::UInt(u) => i64::try_from(*u).map_or(Self::UInt(*u), Self::Int),
            Value::Float(f) => Self::Float(*f),
            Value::String(s) => Self::Str(s.as_str().into()),
            Value::Json(text) => Self::Json(text.as_str().into()),
            Value::List(items) => {
                Self::Json(Value::List(items.clone()).to_json().to_string().into())
            }
        }
    }
}

// Identity (group keys, distinct values): the same JSON value. 1 and 1.0 are different
// values (as written), NaN equals itself; arrays and objects by their text.
impl PartialEq for Val {
    fn eq(&self, other: &Self) -> bool {
        same(&self.as_ref(), other)
    }
}

impl Eq for Val {}

impl Hash for Val {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_ref(&self.as_ref(), state);
    }
}

/// The hash of a value's identity; the same for a [`Val`] and the [`ValRef`] it came from.
pub(crate) fn hash_ref<H: Hasher>(value: &ValRef<'_>, state: &mut H) {
    match value {
        ValRef::Null => state.write_u8(0),
        ValRef::Bool(b) => {
            state.write_u8(1);
            b.hash(state);
        }
        ValRef::Int(i) => {
            state.write_u8(2);
            i.hash(state);
        }
        ValRef::UInt(u) => {
            state.write_u8(3);
            u.hash(state);
        }
        ValRef::Float(f) => {
            state.write_u8(4);
            f.to_bits().hash(state);
        }
        ValRef::Str(s) => {
            state.write_u8(5);
            s.as_ref().hash(state);
        }
        ValRef::Json(text) => {
            state.write_u8(6);
            text.hash(state);
        }
    }
}

/// Identity of a borrowed and an owned value (see `PartialEq for Val`).
pub(crate) fn same(a: &ValRef<'_>, b: &Val) -> bool {
    match (a, b) {
        (ValRef::Null, Val::Null) => true,
        (ValRef::Bool(x), Val::Bool(y)) => x == y,
        (ValRef::Int(x), Val::Int(y)) => x == y,
        (ValRef::UInt(x), Val::UInt(y)) => x == y,
        (ValRef::Float(x), Val::Float(y)) => x.to_bits() == y.to_bits(),
        (ValRef::Str(x), Val::Str(y)) => x.as_ref() == y.as_ref(),
        (ValRef::Json(x), Val::Json(y)) => *x == y.as_ref(),
        _ => false,
    }
}

/// A borrowed value looked up in a set of owned ones.
pub(crate) struct ValKey<'v, 'a>(pub &'v ValRef<'a>);

impl Hash for ValKey<'_, '_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_ref(self.0, state);
    }
}

impl indexmap::Equivalent<Val> for ValKey<'_, '_> {
    fn equivalent(&self, key: &Val) -> bool {
        same(self.0, key)
    }
}

/// The key of a group: its `group_by` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupKey(pub Box<[Val]>);

impl Hash for GroupKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.0.len());
        for v in &self.0 {
            hash_ref(&v.as_ref(), state);
        }
    }
}

/// The values of a line, looked up among the groups.
pub(crate) struct GroupKeyRef<'v, 'a>(pub &'v [Option<ValRef<'a>>]);

impl Hash for GroupKeyRef<'_, '_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.0.len());
        for v in self.0 {
            hash_ref(v.as_ref().unwrap_or(&ValRef::Null), state);
        }
    }
}

impl indexmap::Equivalent<GroupKey> for GroupKeyRef<'_, '_> {
    fn equivalent(&self, key: &GroupKey) -> bool {
        self.0.len() == key.0.len()
            && self
                .0
                .iter()
                .zip(key.0.iter())
                .all(|(a, b)| same(a.as_ref().unwrap_or(&ValRef::Null), b))
    }
}

impl GroupKeyRef<'_, '_> {
    pub(crate) fn to_owned(&self) -> GroupKey {
        GroupKey(
            self.0
                .iter()
                .map(|v| v.as_ref().map_or(Val::Null, ValRef::to_owned))
                .collect(),
        )
    }
}

/// Compare two numbers exactly where possible.
fn cmp_numbers(a: &ValRef<'_>, b: &ValRef<'_>) -> Option<Ordering> {
    use ValRef::{Float, Int, UInt};
    match (a, b) {
        (Int(x), Int(y)) => Some(x.cmp(y)),
        (UInt(x), UInt(y)) => Some(x.cmp(y)),
        // A UInt is above i64::MAX, so above every Int.
        (Int(_), UInt(_)) => Some(Ordering::Less),
        (UInt(_), Int(_)) => Some(Ordering::Greater),
        (Float(x), Float(y)) => x.partial_cmp(y),
        (Int(x), Float(y)) => cmp_int_float(i128::from(*x), *y),
        (UInt(x), Float(y)) => cmp_int_float(i128::from(*x), *y),
        (Float(x), Int(y)) => cmp_int_float(i128::from(*y), *x).map(Ordering::reverse),
        (Float(x), UInt(y)) => cmp_int_float(i128::from(*y), *x).map(Ordering::reverse),
        _ => None,
    }
}

/// An integer (from `i64` or `u64`) against a float, exactly: no rounding of the integer.
fn cmp_int_float(int: i128, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    // Every i64 and u64 is within (-2^64, 2^64).
    const TWO_64: f64 = 18_446_744_073_709_551_616.0;
    if float >= TWO_64 {
        return Some(Ordering::Less);
    }
    if float <= -TWO_64 {
        return Some(Ordering::Greater);
    }
    let whole = float.trunc();
    // Exact: |whole| < 2^64 and it has no fraction.
    let whole_int = whole as i128;
    Some(int.cmp(&whole_int).then_with(|| {
        // Same whole part: the float's fraction decides.
        if float > whole {
            Ordering::Less
        } else if float < whole {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }))
}

fn is_number(v: &ValRef<'_>) -> bool {
    matches!(v, ValRef::Int(_) | ValRef::UInt(_) | ValRef::Float(_))
}

/// The comparison of predicates: numbers by value, strings by code point, booleans and
/// nulls among themselves. `None` when the two can't be compared (different types, NaN,
/// arrays/objects).
pub(crate) fn compare(a: &ValRef<'_>, b: &ValRef<'_>) -> Option<Ordering> {
    match (a, b) {
        (ValRef::Null, ValRef::Null) => Some(Ordering::Equal),
        (ValRef::Bool(x), ValRef::Bool(y)) => Some(x.cmp(y)),
        (ValRef::Str(x), ValRef::Str(y)) => Some(x.as_ref().cmp(y.as_ref())),
        (x, y) if is_number(x) && is_number(y) => cmp_numbers(x, y),
        _ => None,
    }
}

fn rank(v: &ValRef<'_>) -> u8 {
    match v {
        ValRef::Null => 0,
        ValRef::Bool(_) => 1,
        ValRef::Int(_) | ValRef::UInt(_) | ValRef::Float(_) => 2,
        ValRef::Str(_) => 3,
        ValRef::Json(_) => 4,
    }
}

/// A total order for `min` / `max`: null < booleans < numbers < strings < arrays/objects
/// (by their text); NaN after every other number.
pub(crate) fn total_cmp(a: &ValRef<'_>, b: &ValRef<'_>) -> Ordering {
    let by_rank = rank(a).cmp(&rank(b));
    if by_rank != Ordering::Equal {
        return by_rank;
    }
    match (a, b) {
        (ValRef::Json(x), ValRef::Json(y)) => x.cmp(y),
        (x, y) if is_number(x) => cmp_numbers(x, y).unwrap_or_else(|| {
            let x_nan = matches!(x, ValRef::Float(f) if f.is_nan());
            let y_nan = matches!(y, ValRef::Float(f) if f.is_nan());
            x_nan.cmp(&y_nan)
        }),
        (x, y) => compare(x, y).unwrap_or(Ordering::Equal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_parse_as_written() {
        assert!(matches!(parse_number("12"), Some(ValRef::Int(12))));
        assert!(matches!(parse_number("-3"), Some(ValRef::Int(-3))));
        assert!(matches!(
            parse_number("18446744073709551615"),
            Some(ValRef::UInt(u64::MAX))
        ));
        assert!(matches!(parse_number("1.5"), Some(ValRef::Float(f)) if f == 1.5));
        assert!(matches!(parse_number("1e3"), Some(ValRef::Float(f)) if f == 1000.0));
        // Too large for u64: a float.
        assert!(matches!(
            parse_number("99999999999999999999999"),
            Some(ValRef::Float(_))
        ));
    }

    #[test]
    fn comparison_across_number_kinds() {
        let one = ValRef::Int(1);
        let one_f = ValRef::Float(1.0);
        assert_eq!(compare(&one, &one_f), Some(Ordering::Equal));
        assert_eq!(
            compare(&ValRef::Int(i64::MAX), &ValRef::UInt(u64::MAX)),
            Some(Ordering::Less)
        );
        assert_eq!(compare(&one, &ValRef::Str("1".into())), None);
        assert_eq!(compare(&ValRef::Float(f64::NAN), &one), None);
    }

    #[test]
    fn total_order_ranks_types() {
        let values = [
            ValRef::Json("[1]"),
            ValRef::Str("a".into()),
            ValRef::Float(f64::NAN),
            ValRef::Int(2),
            ValRef::Bool(true),
            ValRef::Null,
        ];
        let mut sorted = values.to_vec();
        sorted.sort_by(total_cmp);
        let ranks: Vec<u8> = sorted.iter().map(rank).collect();
        assert_eq!(ranks, [0, 1, 2, 2, 3, 4]);
        assert!(matches!(sorted[2], ValRef::Int(2)));
    }

    #[test]
    fn integers_and_floats_compare_exactly() {
        let two_53 = 9_007_199_254_740_992_i64;
        // 2^53 + 1 isn't a float; casting it would round it to 2^53.
        assert_eq!(
            compare(&ValRef::Int(two_53 + 1), &ValRef::Float(two_53 as f64)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare(&ValRef::Float(two_53 as f64), &ValRef::Int(two_53 + 1)),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare(&ValRef::Int(3), &ValRef::Float(3.5)),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare(&ValRef::Int(-3), &ValRef::Float(-3.5)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare(&ValRef::UInt(u64::MAX), &ValRef::Float(1.9e19)),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare(&ValRef::Int(i64::MIN), &ValRef::Float(-1e30)),
            Some(Ordering::Greater)
        );
        // Transitive across kinds (min/max must not depend on order).
        let values = [
            ValRef::Int(two_53),
            ValRef::Float(two_53 as f64),
            ValRef::Int(two_53 + 1),
        ];
        assert_eq!(total_cmp(&values[0], &values[2]), Ordering::Less);
        assert_eq!(total_cmp(&values[1], &values[2]), Ordering::Less);
    }

    #[test]
    fn public_uints_are_normalized() {
        assert_eq!(Val::from_value(&Value::UInt(5)), Val::Int(5));
        assert_eq!(Val::from_value(&Value::UInt(u64::MAX)), Val::UInt(u64::MAX));
    }

    #[test]
    fn identity_distinguishes_int_and_float() {
        assert_ne!(Val::Int(1), Val::Float(1.0));
        assert_eq!(Val::Float(f64::NAN), Val::Float(f64::NAN));
    }
}
