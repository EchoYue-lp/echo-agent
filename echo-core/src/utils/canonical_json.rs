//! Deterministic JSON encoding for hashes and integrity contracts.

use serde::Serialize;

/// Serialize a value with object keys sorted recursively at every depth.
///
/// The explicit sort keeps the wire bytes stable even if `serde_json` is
/// compiled with an insertion-ordered map implementation in another consumer.
pub fn canonical_json_bytes<T: Serialize + ?Sized>(
    value: &T,
) -> Result<Vec<u8>, serde_json::Error> {
    canonical_json_value_bytes(serde_json::to_value(value)?)
}

/// Consume a JSON value already produced by parsing or typed validation.
///
/// This avoids rebuilding an owned tree through `Serialize`. Values made with
/// unchecked numeric constructors must use [`canonical_json_bytes`] to retain
/// its serialization validation and numeric normalization.
pub fn canonical_json_value_bytes(
    mut value: serde_json::Value,
) -> Result<Vec<u8>, serde_json::Error> {
    sort_value(&mut value);
    serde_json::to_vec(&value)
}

fn sort_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                sort_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            if map.keys().is_sorted() {
                for nested in map.values_mut() {
                    sort_value(nested);
                }
            } else {
                let mut entries = std::mem::take(map).into_iter().collect::<Vec<_>>();
                entries.sort_by(|left, right| left.0.cmp(&right.0));
                for (key, mut nested) in entries {
                    sort_value(&mut nested);
                    map.insert(key, nested);
                }
            }
        }
        // serde_json 1.0.157 now preserves integer -0. Keep the previous
        // digest representation while retaining -0.0 and exponent spellings.
        serde_json::Value::Number(n) if n.as_str() == "-0" => *n = 0.into(),
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursively_sorts_nested_object_keys() -> Result<(), serde_json::Error> {
        let forward: serde_json::Value =
            serde_json::from_str(r#"{"outer":{"alpha":1,"omega":2},"tail":3}"#)?;
        let reverse: serde_json::Value =
            serde_json::from_str(r#"{"tail":3,"outer":{"omega":2,"alpha":1}}"#)?;

        assert_eq!(
            canonical_json_bytes(&forward)?,
            canonical_json_bytes(&reverse)?
        );
        Ok(())
    }

    #[test]
    fn parsed_values_preserve_fixed_canonical_bytes() -> Result<(), serde_json::Error> {
        for (input, expected) in [
            (
                r#"{"z":[{"b":"中🙂","a":"\u0000\n\"\\\\"},false,null,[]],"a":{"z":{},"a":[3,2,1]}}"#,
                r#"{"a":{"a":[3,2,1],"z":{}},"z":[{"a":"\u0000\n\"\\\\","b":"中🙂"},false,null,[]]}"#,
            ),
            (
                "[9007199254740993,18446744073709551616,-9223372036854775809,340282366920938463463374607431768211456]",
                "[9007199254740993,18446744073709551616,-9223372036854775809,340282366920938463463374607431768211456]",
            ),
            (
                "[0,-0,0.0,-0.0,1.2300,1E2,1e+02,1e-0002,1.00E+0003,1e4000]",
                "[0,0,0.0,-0.0,1.2300,1e+2,1e+02,1e-0002,1.00e+0003,1e+4000]",
            ),
            (
                r#"{"null":null,"false":false,"array":[],"object":{},"text":""}"#,
                r#"{"array":[],"false":false,"null":null,"object":{},"text":""}"#,
            ),
            (
                r#"{"a":{"z":1,"a":2},"b":[{"z":3,"a":4}]}"#,
                r#"{"a":{"a":2,"z":1},"b":[{"a":4,"z":3}]}"#,
            ),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(input)?;
            assert_eq!(canonical_json_bytes(&parsed)?, expected.as_bytes());
            assert_eq!(canonical_json_value_bytes(parsed)?, expected.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn generic_encoding_keeps_custom_serialize_rejection() {
        struct Rejected;
        impl Serialize for Rejected {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom(
                    "original serialization rejection",
                ))
            }
        }
        assert!(canonical_json_bytes(&Rejected).is_err());
    }

    #[test]
    fn generic_encoding_keeps_unchecked_number_validation() {
        // Reproduce the arbitrary-precision number wire format without using
        // serde_json's version-specific, hidden NumberTestingExt constructor.
        #[derive(Serialize)]
        #[serde(rename = "$serde_json::private::Number")]
        struct UncheckedNumber {
            #[serde(rename = "$serde_json::private::Number")]
            raw: &'static str,
        }

        let valid = UncheckedNumber {
            raw: "123456789012345678901",
        };
        assert_eq!(
            canonical_json_bytes(&valid).ok().as_deref(),
            Some(b"123456789012345678901".as_slice())
        );
        let invalid = UncheckedNumber {
            raw: "not-a-json-number",
        };
        assert!(canonical_json_bytes(&invalid).is_err());
    }
}
