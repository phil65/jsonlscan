//! Values of a result as JS values.
//!
//! napi converts a `serde_json::Value`, too, but fails above 128 levels or a million values,
//! and with it the whole query. Here only what `jsonlscan` can't read becomes `null`.

use std::fmt;
use std::ptr;

use jsonlscan::Value;
use napi::bindgen_prelude::{Null, ToNapiValue};
use napi::{Error, Result, check_status, sys};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

/// A value of a row.
pub struct Cell(pub Value);

impl ToNapiValue for Cell {
    unsafe fn to_napi_value(env: sys::napi_env, cell: Self) -> Result<sys::napi_value> {
        // SAFETY: `env` is the caller's, valid for this call.
        unsafe { to_js(env, &cell.0) }
    }
}

/// # Safety
/// `env` must be valid, as for `ToNapiValue::to_napi_value`.
unsafe fn to_js(env: sys::napi_env, value: &Value) -> Result<sys::napi_value> {
    // SAFETY (all blocks): `env` is valid, and the values were just created with it.
    match value {
        Value::Null => unsafe { Null::to_napi_value(env, Null) },
        Value::Bool(b) => unsafe { bool::to_napi_value(env, *b) },
        Value::Int(i) => unsafe { integer(env, *i) },
        Value::UInt(u) => unsafe { integer(env, *u) },
        Value::Float(f) => unsafe { float(env, *f) },
        Value::String(s) => unsafe { <&str>::to_napi_value(env, s) },
        Value::Json(text) => {
            let mut failed = None;
            let seed = JsSeed {
                env,
                failed: &mut failed,
            };
            match (jsonlscan::deserialize_json_text(text, seed), failed) {
                (Ok(js), _) => Ok(js),
                (Err(_), Some(error)) => Err(error),
                (Err(_), None) => unsafe { Null::to_napi_value(env, Null) },
            }
        }
        Value::List(items) => {
            let array = unsafe { new_array(env, items.len())? };
            for (index, item) in (0..).zip(items) {
                unsafe { set_element(env, array, index, to_js(env, item)?)? };
            }
            Ok(array)
        }
    }
}

/// A number, or a `BigInt` when a number isn't exact (from 2^53).
unsafe fn integer(env: sys::napi_env, n: impl Into<serde_json::Number>) -> Result<sys::napi_value> {
    unsafe { serde_json::Number::to_napi_value(env, n.into()) }
}

/// `null` when it isn't finite, like `JSON.stringify`.
unsafe fn float(env: sys::napi_env, f: f64) -> Result<sys::napi_value> {
    if f.is_finite() {
        unsafe { f64::to_napi_value(env, f) }
    } else {
        unsafe { Null::to_napi_value(env, Null) }
    }
}

unsafe fn new_array(env: sys::napi_env, len: usize) -> Result<sys::napi_value> {
    let mut array = ptr::null_mut();
    check_status!(
        unsafe { sys::napi_create_array_with_length(env, len, &raw mut array) },
        "can't create an array"
    )?;
    Ok(array)
}

unsafe fn set_element(
    env: sys::napi_env,
    array: sys::napi_value,
    index: u32,
    value: sys::napi_value,
) -> Result<()> {
    check_status!(
        unsafe { sys::napi_set_element(env, array, index, value) },
        "can't set element {index} of an array"
    )
}

/// Builds the JS value of a JSON text.
struct JsSeed<'e> {
    env: sys::napi_env,
    /// Why creating a JS value failed (nothing the text is to blame for).
    failed: &'e mut Option<Error>,
}

impl JsSeed<'_> {
    fn check<T, E: de::Error>(&mut self, result: Result<T>) -> std::result::Result<T, E> {
        result.map_err(|error| {
            *self.failed = Some(error);
            E::custom("can't create a JS value")
        })
    }

    fn child(&mut self) -> JsSeed<'_> {
        JsSeed {
            env: self.env,
            failed: self.failed,
        }
    }
}

impl<'de> DeserializeSeed<'de> for JsSeed<'_> {
    type Value = sys::napi_value;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

// SAFETY (all blocks): `env` is the one `to_js` got, and the values were created with it in the
// same call.
impl<'de> Visitor<'de> for JsSeed<'_> {
    type Value = sys::napi_value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_unit<E: de::Error>(mut self) -> std::result::Result<Self::Value, E> {
        let js = unsafe { Null::to_napi_value(self.env, Null) };
        self.check(js)
    }

    fn visit_bool<E: de::Error>(mut self, v: bool) -> std::result::Result<Self::Value, E> {
        let js = unsafe { bool::to_napi_value(self.env, v) };
        self.check(js)
    }

    fn visit_i64<E: de::Error>(mut self, v: i64) -> std::result::Result<Self::Value, E> {
        let js = unsafe { integer(self.env, v) };
        self.check(js)
    }

    fn visit_u64<E: de::Error>(mut self, v: u64) -> std::result::Result<Self::Value, E> {
        let js = unsafe { integer(self.env, v) };
        self.check(js)
    }

    fn visit_f64<E: de::Error>(mut self, v: f64) -> std::result::Result<Self::Value, E> {
        let js = unsafe { float(self.env, v) };
        self.check(js)
    }

    fn visit_str<E: de::Error>(mut self, v: &str) -> std::result::Result<Self::Value, E> {
        let js = unsafe { <&str>::to_napi_value(self.env, v) };
        self.check(js)
    }

    fn visit_seq<A: SeqAccess<'de>>(
        mut self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let array = unsafe { new_array(self.env, 0) };
        let array = self.check(array)?;
        let mut index = 0;
        while let Some(item) = seq.next_element_seed(self.child())? {
            let set = unsafe { set_element(self.env, array, index, item) };
            self.check(set)?;
            index += 1;
        }
        Ok(array)
    }

    fn visit_map<A: MapAccess<'de>>(
        mut self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut object = ptr::null_mut();
        let created = check_status!(
            unsafe { sys::napi_create_object(self.env, &raw mut object) },
            "can't create an object"
        );
        self.check(created)?;
        // A key is built as a JS string, like a string value.
        while let Some(key) = map.next_key_seed(self.child())? {
            let value = map.next_value_seed(self.child())?;
            let set = check_status!(
                unsafe { sys::napi_set_property(self.env, object, key, value) },
                "can't set a property of an object"
            );
            self.check(set)?;
        }
        Ok(object)
    }
}
