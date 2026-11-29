//! Jackson's default scalar coercions, so request bodies and backend snapshots are read exactly as
//! the Java service reads them: numbers may arrive as strings (`"12"`), floats are truncated to
//! integers (`2035.7` is `2035`), numbers and booleans are accepted as text, an empty string is
//! `null` for a number, and an explicit `null` is the same as a missing field. Anything else
//! (an object where a scalar belongs, `true` for a number, `"abc"` for a number) is a type error,
//! which the Java service answers as "Malformed JSON request".

use std::str::FromStr;

use rust_decimal::Decimal;
use serde_json::Value;

/// The value cannot be coerced to the requested type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeError;

/// `Long`/`long` binding.
///
/// # Errors
/// The value is not an integer, a float in range, or a string holding an integer.
pub fn long(value: Option<&Value>) -> Result<Option<i64>, TypeError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number_to_i64(&number.to_string()).map(Some),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            let text = text.strip_prefix('+').unwrap_or(text);
            text.parse::<i64>().map(Some).map_err(|_| TypeError)
        }
        Some(_) => Err(TypeError),
    }
}

/// `Integer`/`int` binding.
///
/// # Errors
/// As [`long`], or the value is outside the 32-bit range.
pub fn int(value: Option<&Value>) -> Result<Option<i32>, TypeError> {
    long(value)?.map_or(Ok(None), |wide| {
        i32::try_from(wide).map(Some).map_err(|_| TypeError)
    })
}

/// `String` binding: text as is, numbers and booleans as their JSON text.
///
/// # Errors
/// The value is an object or an array.
pub fn string(value: Option<&Value>) -> Result<Option<String>, TypeError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(Value::Number(number)) => Ok(Some(number.to_string())),
        Some(Value::Bool(flag)) => Ok(Some(flag.to_string())),
        Some(_) => Err(TypeError),
    }
}

/// `BigDecimal` binding.
///
/// # Errors
/// The value is not a number or a string holding one.
pub fn decimal(value: Option<&Value>) -> Result<Option<Decimal>, TypeError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => parse_decimal(&number.to_string()).map(Some),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            parse_decimal(text).map(Some)
        }
        Some(_) => Err(TypeError),
    }
}

/// A decimal in plain (`42.50`) or scientific (`4.25E+1`) notation.
///
/// # Errors
/// The text is not a number `rust_decimal` can hold.
pub fn parse_decimal(text: &str) -> Result<Decimal, TypeError> {
    Decimal::from_str(text)
        .or_else(|_| Decimal::from_scientific(text))
        .map_err(|_| TypeError)
}

/// Java's `UUID.fromString`, which also accepts short groups (`1-2-3-4-5`): five dash-separated
/// hex groups, at most 36 characters, each group masked to its width.
#[must_use]
pub fn java_uuid(text: &str) -> Option<uuid::Uuid> {
    if text.len() > 36 {
        return None;
    }
    let groups: Vec<&str> = text.split('-').collect();
    if groups.len() != 5 {
        return None;
    }
    let widths = [32u32, 16, 16, 16, 48];
    let mut values = [0u64; 5];
    for (index, group) in groups.iter().enumerate() {
        if group.is_empty() || group.len() > 16 || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let value = u64::from_str_radix(group, 16).ok()?;
        values[index] = value & ((1u64 << widths[index]) - 1);
    }
    let most = (values[0] << 32) | (values[1] << 16) | values[2];
    let least = (values[3] << 48) | values[4];
    Some(uuid::Uuid::from_u64_pair(most, least))
}

/// A JSON number's text as a truncated 64-bit integer (Jackson's `ACCEPT_FLOAT_AS_INT`).
fn number_to_i64(text: &str) -> Result<i64, TypeError> {
    if let Ok(exact) = text.parse::<i64>() {
        return Ok(exact);
    }
    let decimal = parse_decimal(text)?;
    i64::try_from(decimal.trunc()).map_err(|_| TypeError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn integers_accept_strings_and_truncate_floats() {
        assert_eq!(long(Some(&json!(42))), Ok(Some(42)));
        assert_eq!(long(Some(&json!("42"))), Ok(Some(42)));
        assert_eq!(long(Some(&json!(" 7 "))), Ok(Some(7)));
        assert_eq!(long(Some(&json!(113.9))), Ok(Some(113)));
        assert_eq!(long(Some(&json!(-1.5))), Ok(Some(-1)));
        assert_eq!(long(Some(&json!(""))), Ok(None));
        assert_eq!(long(Some(&Value::Null)), Ok(None));
        assert_eq!(long(None), Ok(None));
        assert_eq!(long(Some(&json!("12.5"))), Err(TypeError));
        assert_eq!(long(Some(&json!(true))), Err(TypeError));
        assert_eq!(long(Some(&json!({}))), Err(TypeError));
        assert_eq!(int(Some(&json!(2_147_483_648_i64))), Err(TypeError));
    }

    #[test]
    fn strings_accept_numbers_and_booleans_as_text() {
        assert_eq!(string(Some(&json!(987))), Ok(Some("987".into())));
        let big: Value = serde_json::from_str("4242424242424242").unwrap();
        assert_eq!(string(Some(&big)), Ok(Some("4242424242424242".into())));
        assert_eq!(string(Some(&json!(false))), Ok(Some("false".into())));
        assert_eq!(string(Some(&json!([]))), Err(TypeError));
    }

    #[test]
    fn uuids_are_parsed_like_java() {
        let canonical = "4447cd2c-cda1-4ed9-aa56-d1949a686cd5";
        assert_eq!(java_uuid(canonical).unwrap().to_string(), canonical);
        assert_eq!(
            java_uuid("4447CD2C-CDA1-4ED9-AA56-D1949A686CD5")
                .unwrap()
                .to_string(),
            canonical
        );
        assert_eq!(
            java_uuid("1-2-3-4-5").unwrap().to_string(),
            "00000001-0002-0003-0004-000000000005"
        );
        for invalid in [
            "abc",
            "1-2-3-4",
            "1-2-3-4-5-6",
            "1--3-4-5",
            "g-2-3-4-5",
            &format!("{canonical}0"),
        ] {
            assert_eq!(java_uuid(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn decimals_keep_their_digits() {
        let exact: Value = serde_json::from_str("42.50").unwrap();
        assert_eq!(decimal(Some(&exact)).unwrap().unwrap().to_string(), "42.50");
        assert_eq!(
            decimal(Some(&json!("19.995")))
                .unwrap()
                .unwrap()
                .to_string(),
            "19.995"
        );
        let scientific: Value = serde_json::from_str("1.5E+1").unwrap();
        assert_eq!(
            decimal(Some(&scientific)).unwrap().unwrap().to_string(),
            "15"
        );
        assert_eq!(decimal(Some(&json!("x"))), Err(TypeError));
    }
}
