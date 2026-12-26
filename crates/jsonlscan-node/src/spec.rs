//! Queries from JS values.

use std::ptr;

use napi::bindgen_prelude::FromNapiValue;
use napi::{Result, ValueType, check_status, sys};

/// A query as the caller wrote it.
pub enum Spec {
    Json(serde_json::Value),
    /// It holds a `BigInt` that doesn't fit 64 bits (napi turns those into strings, which would
    /// then be compared as strings).
    OutOfRange,
}

impl FromNapiValue for Spec {
    unsafe fn from_napi_value(env: sys::napi_env, js: sys::napi_value) -> Result<Self> {
        // SAFETY: `env` and `js` are the caller's, valid for this call.
        let value = unsafe { serde_json::Value::from_napi_value(env, js)? };
        Ok(if unsafe { holds_large_bigint(env, js, &value)? } {
            Self::OutOfRange
        } else {
            Self::Json(value)
        })
    }
}

/// Whether a string in `value` is a `BigInt` in `js`, which `value` was converted from.
///
/// # Safety
/// `env` and `js` must be valid, as for `FromNapiValue::from_napi_value`.
unsafe fn holds_large_bigint(
    env: sys::napi_env,
    js: sys::napi_value,
    value: &serde_json::Value,
) -> Result<bool> {
    // SAFETY (all blocks): `env` is valid, and so are `js` and what is read from it.
    match value {
        serde_json::Value::String(_) => {
            let mut kind = 0;
            check_status!(
                unsafe { sys::napi_typeof(env, js, &raw mut kind) },
                "can't read the type of a value"
            )?;
            Ok(ValueType::from(kind) == ValueType::BigInt)
        }
        serde_json::Value::Array(items) => {
            for (index, item) in (0..).zip(items) {
                let mut element = ptr::null_mut();
                check_status!(
                    unsafe { sys::napi_get_element(env, js, index, &raw mut element) },
                    "can't read element {index} of an array"
                )?;
                if unsafe { holds_large_bigint(env, element, item)? } {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                let mut name = ptr::null_mut();
                let mut property = ptr::null_mut();
                let len = key.len().cast_signed();
                check_status!(
                    unsafe {
                        sys::napi_create_string_utf8(env, key.as_ptr().cast(), len, &raw mut name)
                    },
                    "can't create a key"
                )?;
                check_status!(
                    unsafe { sys::napi_get_property(env, js, name, &raw mut property) },
                    "can't read a property of an object"
                )?;
                if unsafe { holds_large_bigint(env, property, item)? } {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}
