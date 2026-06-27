//! Canonical JSON hashing — contract A1 (`SPACanonicalJsonV1`).
//!
//! Security-critical: produces deterministic identities for approval subjects,
//! capability grants, idempotency keys and prepared-invocation identity. Must be
//! order-independent over object keys and MUST NEVER panic on the input value
//! path — every failure returns a `CanonicalizationError`.
//!
//! Canonicalization runs through a custom `serde::Serializer`
//! (`CanonicalSerializer`) that constrains numbers AT THE SOURCE. Routing through
//! `serde_json::Value` is unsound for this purpose: `serde_json::Value` cannot
//! hold non-finite floats, so `to_value(&Struct{ x: NaN })` silently coerces the
//! field to `null` before any validation runs — making `{x:NaN}`, `{x:Inf}` and
//! `{x:null}` collide. The custom serializer sees the `f64` directly and rejects
//! it (contract A1 / P0 acceptance test #2).

use std::fmt;

use serde::ser::{
    self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
};

/// Canonical serialization version tag (contract A1).
pub const CANON_VERSION: &str = "SPACanonicalJsonV1";

/// Errors produced while canonicalizing a value. Never panics on input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalizationError {
    /// A non-finite float (NaN / +Inf / -Inf) appeared in the payload.
    NonFiniteNumber,
    /// A float appeared in the payload. Policy: no `f64`/`f32` is permitted in a
    /// hashed payload — callers use integers or string-decimal objects.
    FractionalFloat,
    /// An integer fell outside the canonical i64/u64 representable range.
    IntegerOutOfRange,
    /// A serde error escaped from the value being serialized.
    Serialize(String),
}

impl fmt::Display for CanonicalizationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CanonicalizationError::NonFiniteNumber => {
                f.write_str("non-finite float (NaN/Inf) is not permitted in a hashed payload")
            }
            CanonicalizationError::FractionalFloat => f.write_str(
                "floats are not permitted in a hashed payload; use integers or string-decimals",
            ),
            CanonicalizationError::IntegerOutOfRange => {
                f.write_str("integer is outside the canonical i64/u64 representable range")
            }
            CanonicalizationError::Serialize(msg) => write!(f, "serialization error: {msg}"),
        }
    }
}

impl std::error::Error for CanonicalizationError {}

impl ser::Error for CanonicalizationError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        CanonicalizationError::Serialize(msg.to_string())
    }
}

/// blake3 hash of the canonical byte encoding, as lowercase hex (64 chars).
pub fn canonical_hash<T: Serialize>(value: &T) -> Result<String, CanonicalizationError> {
    Ok(blake3::hash(&canonical_bytes(value)?).to_hex().to_string())
}

/// Deterministic UTF-8 byte encoding of `value` under `SPACanonicalJsonV1`.
///
/// Object/struct keys are sorted bytewise so the encoding is independent of
/// field/insertion order. Numbers are constrained to integers; floats (finite or
/// not) are rejected at the serializer source (see `CanonicalSerializer`).
pub fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, CanonicalizationError> {
    let mut out = String::new();
    value.serialize(CanonicalSerializer { out: &mut out })?;
    Ok(out.into_bytes())
}

/// A `serde::Serializer` that writes canonical `SPACanonicalJsonV1` text into a
/// borrowed `String`. Numbers are validated at the source; map/struct keys are
/// buffered then sorted bytewise.
struct CanonicalSerializer<'a> {
    out: &'a mut String,
}

/// Serialize a string with serde_json's escaping (handles supplementary-plane
/// chars and control chars deterministically) and append it to `out`.
fn write_json_string(string: &str, out: &mut String) -> Result<(), CanonicalizationError> {
    let escaped = serde_json::to_string(string)
        .map_err(|err| CanonicalizationError::Serialize(err.to_string()))?;
    out.push_str(&escaped);
    Ok(())
}

impl<'a> Serializer for CanonicalSerializer<'a> {
    type Ok = ();
    type Error = CanonicalizationError;

    type SerializeSeq = SeqEmitter<'a>;
    type SerializeTuple = SeqEmitter<'a>;
    type SerializeTupleStruct = SeqEmitter<'a>;
    type SerializeTupleVariant = SeqEmitter<'a>;
    type SerializeMap = MapEmitter<'a>;
    type SerializeStruct = MapEmitter<'a>;
    type SerializeStructVariant = MapEmitter<'a>;

    fn serialize_bool(self, value: bool) -> Result<(), Self::Error> {
        self.out.push_str(if value { "true" } else { "false" });
        Ok(())
    }

    fn serialize_i8(self, value: i8) -> Result<(), Self::Error> {
        self.serialize_i64(value as i64)
    }
    fn serialize_i16(self, value: i16) -> Result<(), Self::Error> {
        self.serialize_i64(value as i64)
    }
    fn serialize_i32(self, value: i32) -> Result<(), Self::Error> {
        self.serialize_i64(value as i64)
    }
    fn serialize_i64(self, value: i64) -> Result<(), Self::Error> {
        self.out.push_str(&value.to_string());
        Ok(())
    }
    fn serialize_i128(self, value: i128) -> Result<(), Self::Error> {
        // Canonical integer range is i64..=u64; reject anything that would not
        // round-trip rather than silently truncate. The two accepted bands
        // (signed i64 floor, unsigned u64 ceiling) union to i64::MIN..=u64::MAX.
        let in_range =
            (value >= i64::MIN as i128) && (value <= u64::MAX as i128);
        if in_range {
            self.out.push_str(&value.to_string());
            Ok(())
        } else {
            Err(CanonicalizationError::IntegerOutOfRange)
        }
    }

    fn serialize_u8(self, value: u8) -> Result<(), Self::Error> {
        self.serialize_u64(value as u64)
    }
    fn serialize_u16(self, value: u16) -> Result<(), Self::Error> {
        self.serialize_u64(value as u64)
    }
    fn serialize_u32(self, value: u32) -> Result<(), Self::Error> {
        self.serialize_u64(value as u64)
    }
    fn serialize_u64(self, value: u64) -> Result<(), Self::Error> {
        self.out.push_str(&value.to_string());
        Ok(())
    }
    fn serialize_u128(self, value: u128) -> Result<(), Self::Error> {
        if value <= u64::MAX as u128 {
            self.out.push_str(&value.to_string());
            Ok(())
        } else {
            Err(CanonicalizationError::IntegerOutOfRange)
        }
    }

    fn serialize_f32(self, value: f32) -> Result<(), Self::Error> {
        if !value.is_finite() {
            return Err(CanonicalizationError::NonFiniteNumber);
        }
        // Policy: no floats permitted in a hashed payload at all.
        Err(CanonicalizationError::FractionalFloat)
    }
    fn serialize_f64(self, value: f64) -> Result<(), Self::Error> {
        if !value.is_finite() {
            return Err(CanonicalizationError::NonFiniteNumber);
        }
        Err(CanonicalizationError::FractionalFloat)
    }

    fn serialize_char(self, value: char) -> Result<(), Self::Error> {
        let mut buf = [0u8; 4];
        write_json_string(value.encode_utf8(&mut buf), self.out)
    }
    fn serialize_str(self, value: &str) -> Result<(), Self::Error> {
        write_json_string(value, self.out)
    }
    fn serialize_bytes(self, value: &[u8]) -> Result<(), Self::Error> {
        // Encode bytes as a canonical array of integers (deterministic, lossless).
        self.out.push('[');
        for (index, byte) in value.iter().enumerate() {
            if index > 0 {
                self.out.push(',');
            }
            self.out.push_str(&byte.to_string());
        }
        self.out.push(']');
        Ok(())
    }

    fn serialize_none(self) -> Result<(), Self::Error> {
        self.out.push_str("null");
        Ok(())
    }
    fn serialize_some<T>(self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), Self::Error> {
        self.out.push_str("null");
        Ok(())
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Self::Error> {
        self.out.push_str("null");
        Ok(())
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<(), Self::Error> {
        write_json_string(variant, self.out)
    }
    fn serialize_newtype_struct<T>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        // {"Variant": value}
        self.out.push('{');
        write_json_string(variant, self.out)?;
        self.out.push(':');
        value.serialize(CanonicalSerializer { out: self.out })?;
        self.out.push('}');
        Ok(())
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(SeqEmitter::new(self.out))
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Ok(SeqEmitter::new(self.out))
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Ok(SeqEmitter::new(self.out))
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        // {"Variant": [ ... ]}
        self.out.push('{');
        write_json_string(variant, self.out)?;
        self.out.push(':');
        Ok(SeqEmitter::with_suffix(self.out, "}"))
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(MapEmitter::new(self.out))
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(MapEmitter::new(self.out))
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        // {"Variant": { ... }}
        self.out.push('{');
        write_json_string(variant, self.out)?;
        self.out.push(':');
        Ok(MapEmitter::with_suffix(self.out, "}"))
    }
}

/// Emits a canonical JSON array `[e,e,...]`. Elements are emitted in order
/// (sequence order is significant; only object keys are sorted).
struct SeqEmitter<'a> {
    out: &'a mut String,
    first: bool,
    suffix: &'static str,
}

impl<'a> SeqEmitter<'a> {
    fn new(out: &'a mut String) -> Self {
        out.push('[');
        SeqEmitter {
            out,
            first: true,
            suffix: "",
        }
    }
    /// Like `new`, but appends `suffix` after the closing `]` (used to close the
    /// wrapping object for tuple/struct variants).
    fn with_suffix(out: &'a mut String, suffix: &'static str) -> Self {
        out.push('[');
        SeqEmitter {
            out,
            first: true,
            suffix,
        }
    }
    fn element<T>(&mut self, value: &T) -> Result<(), CanonicalizationError>
    where
        T: ?Sized + Serialize,
    {
        if !self.first {
            self.out.push(',');
        }
        self.first = false;
        value.serialize(CanonicalSerializer { out: self.out })
    }
    fn finish(self) -> Result<(), CanonicalizationError> {
        self.out.push(']');
        self.out.push_str(self.suffix);
        Ok(())
    }
}

impl SerializeSeq for SeqEmitter<'_> {
    type Ok = ();
    type Error = CanonicalizationError;
    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.element(value)
    }
    fn end(self) -> Result<(), Self::Error> {
        self.finish()
    }
}
impl SerializeTuple for SeqEmitter<'_> {
    type Ok = ();
    type Error = CanonicalizationError;
    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.element(value)
    }
    fn end(self) -> Result<(), Self::Error> {
        self.finish()
    }
}
impl SerializeTupleStruct for SeqEmitter<'_> {
    type Ok = ();
    type Error = CanonicalizationError;
    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.element(value)
    }
    fn end(self) -> Result<(), Self::Error> {
        self.finish()
    }
}
impl SerializeTupleVariant for SeqEmitter<'_> {
    type Ok = ();
    type Error = CanonicalizationError;
    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.element(value)
    }
    fn end(self) -> Result<(), Self::Error> {
        self.finish()
    }
}

/// Emits a canonical JSON object `{"k":v,...}` with keys sorted bytewise.
///
/// Keys and values arrive separately from serde, so each entry's key text and
/// value text are buffered into a `(String, String)` pair; on `end` the pairs are
/// sorted by key bytes and concatenated. This makes the encoding independent of
/// field/insertion order.
struct MapEmitter<'a> {
    out: &'a mut String,
    entries: Vec<(String, String)>,
    pending_key: Option<String>,
    suffix: &'static str,
}

impl<'a> MapEmitter<'a> {
    fn new(out: &'a mut String) -> Self {
        MapEmitter {
            out,
            entries: Vec::new(),
            pending_key: None,
            suffix: "",
        }
    }
    fn with_suffix(out: &'a mut String, suffix: &'static str) -> Self {
        MapEmitter {
            out,
            entries: Vec::new(),
            pending_key: None,
            suffix,
        }
    }

    /// Serialize a value into its own buffer (so it can be paired with its key
    /// and re-ordered) without touching `self.out`.
    fn value_to_string<T>(value: &T) -> Result<String, CanonicalizationError>
    where
        T: ?Sized + Serialize,
    {
        let mut buf = String::new();
        value.serialize(CanonicalSerializer { out: &mut buf })?;
        Ok(buf)
    }

    fn push_entry(&mut self, key_text: String, value: String) {
        self.entries.push((key_text, value));
    }

    fn finish(self) -> Result<(), CanonicalizationError> {
        let mut entries = self.entries;
        // Bytewise key sort makes the encoding insertion/field-order independent.
        entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
        self.out.push('{');
        for (index, (key_text, value)) in entries.into_iter().enumerate() {
            if index > 0 {
                self.out.push(',');
            }
            self.out.push_str(&key_text);
            self.out.push(':');
            self.out.push_str(&value);
        }
        self.out.push('}');
        self.out.push_str(self.suffix);
        Ok(())
    }
}

impl SerializeMap for MapEmitter<'_> {
    type Ok = ();
    type Error = CanonicalizationError;

    fn serialize_key<T>(&mut self, key: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        // Map keys are serialized through the same canonical serializer; the
        // resulting text is the JSON-escaped key (callers use string keys).
        let key_text = MapEmitter::value_to_string(key)?;
        self.pending_key = Some(key_text);
        Ok(())
    }

    fn serialize_value<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let key_text = self.pending_key.take().ok_or_else(|| {
            CanonicalizationError::Serialize("map value serialized before its key".to_string())
        })?;
        let value_text = MapEmitter::value_to_string(value)?;
        self.push_entry(key_text, value_text);
        Ok(())
    }

    fn end(self) -> Result<(), Self::Error> {
        self.finish()
    }
}

impl SerializeStruct for MapEmitter<'_> {
    type Ok = ();
    type Error = CanonicalizationError;
    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let mut key_text = String::new();
        write_json_string(key, &mut key_text)?;
        let value_text = MapEmitter::value_to_string(value)?;
        self.push_entry(key_text, value_text);
        Ok(())
    }
    fn end(self) -> Result<(), Self::Error> {
        self.finish()
    }
}

impl SerializeStructVariant for MapEmitter<'_> {
    type Ok = ();
    type Error = CanonicalizationError;
    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let mut key_text = String::new();
        write_json_string(key, &mut key_text)?;
        let value_text = MapEmitter::value_to_string(value)?;
        self.push_entry(key_text, value_text);
        Ok(())
    }
    fn end(self) -> Result<(), Self::Error> {
        self.finish()
    }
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
    fn struct_field_order_independent() {
        // Two structs with the same data but declared in a different field order
        // must hash identically (keys are sorted bytewise).
        #[derive(serde::Serialize)]
        struct Ab {
            a: i64,
            b: i64,
        }
        #[derive(serde::Serialize)]
        struct Ba {
            b: i64,
            a: i64,
        }
        assert_eq!(
            canonical_hash(&Ab { a: 2, b: 1 }).unwrap(),
            canonical_hash(&Ba { b: 1, a: 2 }).unwrap()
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
        // json!(1.5) is a serde_json Number that serializes through serialize_f64.
        assert!(matches!(
            canonical_hash(&json!(1.5)),
            Err(CanonicalizationError::FractionalFloat)
        ));
    }

    // ---- Issue 1: real NaN/Inf/float coverage via a struct with an f64 field ----

    #[derive(serde::Serialize)]
    struct F {
        x: f64,
    }

    #[test]
    fn nan_field_is_error() {
        assert!(matches!(
            canonical_hash(&F { x: f64::NAN }),
            Err(CanonicalizationError::NonFiniteNumber)
        ));
    }

    #[test]
    fn inf_field_is_error() {
        assert!(matches!(
            canonical_hash(&F { x: f64::INFINITY }),
            Err(CanonicalizationError::NonFiniteNumber)
        ));
    }

    #[test]
    fn neg_inf_field_is_error() {
        assert!(matches!(
            canonical_hash(&F {
                x: f64::NEG_INFINITY
            }),
            Err(CanonicalizationError::NonFiniteNumber)
        ));
    }

    #[test]
    fn finite_float_field_is_error() {
        assert!(matches!(
            canonical_hash(&F { x: 1.5 }),
            Err(CanonicalizationError::FractionalFloat)
        ));
    }

    #[test]
    fn integer_valued_float_is_also_rejected() {
        // No floats allowed, even integer-valued ones.
        assert!(canonical_hash(&F { x: 2.0 }).is_err());
    }

    #[test]
    fn nan_does_not_silently_collide_with_null() {
        // The original bug: NaN coerced to null before validation, so {x:NaN} and
        // {x:null} hashed identically. We cannot construct a "null via NaN" value
        // anymore — instead we assert NaN errors out rather than producing a hash.
        #[derive(serde::Serialize)]
        struct Opt {
            x: Option<i64>,
        }
        let null_hash = canonical_hash(&Opt { x: None }).unwrap();
        let nan_result = canonical_hash(&F { x: f64::NAN });
        assert!(nan_result.is_err(), "NaN must not produce a hash");
        // And the (errored) NaN path could never equal the legitimate null hash.
        assert!(matches!(
            nan_result,
            Err(CanonicalizationError::NonFiniteNumber)
        ));
        // Sanity: null hashes fine on its own.
        assert_eq!(null_hash.len(), 64);
    }

    #[test]
    fn f32_non_finite_is_error() {
        #[derive(serde::Serialize)]
        struct G {
            y: f32,
        }
        assert!(matches!(
            canonical_hash(&G { y: f32::NAN }),
            Err(CanonicalizationError::NonFiniteNumber)
        ));
        assert!(matches!(
            canonical_hash(&G { y: 1.25_f32 }),
            Err(CanonicalizationError::FractionalFloat)
        ));
    }

    // ---- Issue 2: integer range, no lossy casts ----

    #[test]
    fn large_u64_is_exact() {
        // u64::MAX must round-trip exactly (no float saturation).
        let h = canonical_bytes(&u64::MAX).unwrap();
        assert_eq!(String::from_utf8(h).unwrap(), u64::MAX.to_string());
    }

    #[test]
    fn min_i64_is_exact() {
        let h = canonical_bytes(&i64::MIN).unwrap();
        assert_eq!(String::from_utf8(h).unwrap(), i64::MIN.to_string());
    }

    #[test]
    fn i128_in_range_is_exact() {
        let value: i128 = i64::MAX as i128;
        let h = canonical_bytes(&value).unwrap();
        assert_eq!(String::from_utf8(h).unwrap(), value.to_string());
    }

    #[test]
    fn i128_out_of_range_is_error() {
        let value: i128 = i128::MAX;
        assert!(matches!(
            canonical_bytes(&value),
            Err(CanonicalizationError::IntegerOutOfRange)
        ));
    }

    #[test]
    fn u128_out_of_range_is_error() {
        let value: u128 = u128::MAX;
        assert!(matches!(
            canonical_bytes(&value),
            Err(CanonicalizationError::IntegerOutOfRange)
        ));
    }

    // ---- Issue 3: error type traits ----

    #[test]
    fn error_is_clone_eq_display_and_std_error() {
        let err = CanonicalizationError::NonFiniteNumber;
        let cloned = err.clone();
        assert_eq!(err, cloned);
        assert!(!err.to_string().is_empty());
        // Usable as a std::error::Error trait object.
        let _boxed: Box<dyn std::error::Error> = Box::new(err);
    }

    #[test]
    fn supplementary_plane_char_stable() {
        let a = canonical_hash(&json!({"k":"𝄞"})).unwrap();
        let b = canonical_hash(&json!({"k":"𝄞"})).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn nested_structures_round_trip() {
        // Exercise seq + nested object + sorting together.
        let h1 = canonical_hash(&json!({"z":[1,2,3],"a":{"n":1,"m":2}})).unwrap();
        let h2 = canonical_hash(&json!({"a":{"m":2,"n":1},"z":[1,2,3]})).unwrap();
        assert_eq!(h1, h2);
    }

    #[test]
    fn matches_value_path_for_pure_integer_payloads() {
        // The custom serializer must produce the SAME canonical bytes as a
        // hand-rolled expectation for an integer-only object.
        let bytes = canonical_bytes(&json!({"b":1,"a":2})).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), r#"{"a":2,"b":1}"#);
    }
}
