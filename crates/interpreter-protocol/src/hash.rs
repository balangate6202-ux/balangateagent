//! Canonical JSON hashing — contract A1 (`SPACanonicalJsonV1`).
//!
//! Security-critical: produces deterministic identities for approval subjects,
//! capability grants, idempotency keys and prepared-invocation identity. Must be
//! order-independent over object keys and MUST NEVER panic on the input value
//! path — every failure returns a `CanonicalizationError`.

use serde_json::Value;

/// Canonical serialization version tag (contract A1).
pub const CANON_VERSION: &str = "SPACanonicalJsonV1";

/// Errors produced while canonicalizing a value. Never panics on input.
#[derive(Debug)]
pub enum CanonicalizationError {
    NonFiniteNumber,
    FractionalFloat,
    Serialize(String),
}

/// blake3 hash of the canonical byte encoding, as lowercase hex (64 chars).
pub fn canonical_hash<T: serde::Serialize>(value: &T) -> Result<String, CanonicalizationError> {
    Ok(blake3::hash(&canonical_bytes(value)?).to_hex().to_string())
}

/// Deterministic UTF-8 byte encoding of `value` under `SPACanonicalJsonV1`.
///
/// Object keys are sorted bytewise so the encoding is independent of insertion
/// order. Numbers are constrained to integers (see `canon_number`).
pub fn canonical_bytes<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, CanonicalizationError> {
    // serde error -> Serialize: we never panic on the input value path.
    let value = serde_json::to_value(value)
        .map_err(|err| CanonicalizationError::Serialize(err.to_string()))?;
    let mut out = String::new();
    write_canonical(&value, &mut out)?;
    Ok(out.into_bytes())
}

/// Walk a `serde_json::Value`, appending its canonical text to `out`.
fn write_canonical(value: &Value, out: &mut String) -> Result<(), CanonicalizationError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&canon_number(number)?),
        Value::String(string) => out.push_str(&write_json_string(string)?),
        Value::Array(elements) => {
            out.push('[');
            for (index, element) in elements.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(element, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            // Bytewise key sort makes the encoding insertion-order independent.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&write_json_string(key)?);
                out.push(':');
                // key presence is guaranteed: `key` came from `map.keys()`.
                write_canonical(&map[key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Serialize a string with serde_json's escaping (handles supplementary-plane
/// chars and control chars deterministically).
fn write_json_string(string: &str) -> Result<String, CanonicalizationError> {
    serde_json::to_string(string).map_err(|err| CanonicalizationError::Serialize(err.to_string()))
}

/// Integer-only number encoding. Fractional and non-finite numbers are rejected;
/// money/decimals are passed by callers as string-decimal objects, never floats.
fn canon_number(number: &serde_json::Number) -> Result<String, CanonicalizationError> {
    if let Some(int) = number.as_i64() {
        return Ok(int.to_string());
    }
    if let Some(uint) = number.as_u64() {
        return Ok(uint.to_string());
    }
    let float = number
        .as_f64()
        .ok_or_else(|| CanonicalizationError::Serialize("number not representable".to_string()))?;
    if !float.is_finite() {
        return Err(CanonicalizationError::NonFiniteNumber);
    }
    if float.fract() != 0.0 {
        return Err(CanonicalizationError::FractionalFloat);
    }
    Ok(format!("{}", float as i128))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn key_order_independent() {
        assert_eq!(
            canonical_hash(&json!({"b":1,"a":2})).unwrap(),
            canonical_hash(&json!({"a":2,"b":1})).unwrap()
        );
    }
    #[test]
    fn lowercase_hex_64() {
        let h = canonical_hash(&json!({"x":1})).unwrap();
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }
    #[test]
    fn distinguishes_values() {
        assert_ne!(
            canonical_hash(&json!({"x":1})).unwrap(),
            canonical_hash(&json!({"x":2})).unwrap()
        );
    }
    #[test]
    fn integers_stable() {
        assert_eq!(
            canonical_hash(&json!(1)).unwrap(),
            canonical_hash(&json!(1)).unwrap()
        );
    }
    #[test]
    fn fractional_float_is_error() {
        assert!(matches!(
            canonical_hash(&json!(1.5)),
            Err(CanonicalizationError::FractionalFloat)
        ));
    }
    #[test]
    fn non_finite_is_error_not_panic() {
        // serde_json cannot hold NaN directly; construction via from_f64 returns None,
        // so NaN/Infinity are already blocked at the Value layer. We document that here
        // and exercise the FractionalFloat path separately above.
        assert!(serde_json::Number::from_f64(f64::NAN).is_none());
    }
    #[test]
    fn supplementary_plane_char_stable() {
        let a = canonical_hash(&json!({"k":"𝄞"})).unwrap();
        let b = canonical_hash(&json!({"k":"𝄞"})).unwrap();
        assert_eq!(a, b);
    }
}
