//! Lenient scalar coercions for request bodies and backend snapshots, which clients rely on:
//! numbers may arrive as strings (`"12"`), floats are truncated to integers (`2035.7` is `2035`),
//! numbers and booleans are accepted as text, an empty string is `null` for a number, and an
//! explicit `null` is the same as a missing field. Anything else (an object where a scalar
//! belongs, `true` for a number, `"abc"` for a number) is a type error, answered as "Malformed
//! JSON request".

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
            let text = match text.strip_prefix('+') {
                // str::parse would take a second sign ("++5", "+-5").
                Some(rest) if rest.starts_with(['+', '-']) => return Err(TypeError),
                Some(rest) => rest,
                None => text,
            };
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

/// A decimal: a JSON number or a numeric string.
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

/// A loosely formatted UUID that also accepts short groups (`1-2-3-4-5`): five dash-separated
/// hex groups, at most 36 characters, each group masked to its width.
#[must_use]
pub fn parse_loose_uuid(text: &str) -> Option<uuid::Uuid> {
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

/// A JSON number's text as a 64-bit integer, any fraction truncated.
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
    fn uuids_accept_canonical_and_short_groups() {
        let canonical = "4447cd2c-cda1-4ed9-aa56-d1949a686cd5";
        assert_eq!(parse_loose_uuid(canonical).unwrap().to_string(), canonical);
        assert_eq!(
            parse_loose_uuid("4447CD2C-CDA1-4ED9-AA56-D1949A686CD5")
                .unwrap()
                .to_string(),
            canonical
        );
        assert_eq!(
            parse_loose_uuid("1-2-3-4-5").unwrap().to_string(),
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
            assert_eq!(parse_loose_uuid(invalid), None, "{invalid}");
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

    fn raw(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn integer_strings_take_one_optional_plus_sign() {
        assert_eq!(long(Some(&json!("+5"))), Ok(Some(5)));
        assert_eq!(long(Some(&json!(" -0 "))), Ok(Some(0)));
        assert_eq!(long(Some(&json!("1e2"))), Err(TypeError));
        assert_eq!(long(Some(&json!("0x10"))), Err(TypeError));
        assert_eq!(long(Some(&json!("   "))), Ok(None));
    }

    #[test]
    fn a_doubled_plus_sign_is_a_type_error() {
        assert_eq!(long(Some(&json!("++5"))), Err(TypeError));
        assert_eq!(long(Some(&json!("+-5"))), Err(TypeError));
    }

    #[test]
    fn integer_numbers_cover_exponents_and_the_64_bit_range() {
        assert_eq!(long(Some(&raw("1e2"))), Ok(Some(100)));
        assert_eq!(long(Some(&raw("1.9E1"))), Ok(Some(19)));
        assert_eq!(long(Some(&raw("9223372036854775807"))), Ok(Some(i64::MAX)));
        assert_eq!(long(Some(&raw("-9223372036854775808"))), Ok(Some(i64::MIN)));
        assert_eq!(long(Some(&raw("9223372036854775808"))), Err(TypeError));
        assert_eq!(long(Some(&raw("1e30"))), Err(TypeError));
        assert_eq!(long(Some(&raw("-0.9"))), Ok(Some(0)));
        assert_eq!(long(Some(&json!([1]))), Err(TypeError));
    }

    #[test]
    fn int_keeps_the_32_bit_range() {
        assert_eq!(int(Some(&json!(i32::MAX))), Ok(Some(i32::MAX)));
        assert_eq!(int(Some(&json!(i32::MIN))), Ok(Some(i32::MIN)));
        assert_eq!(int(Some(&json!(-2_147_483_649_i64))), Err(TypeError));
        assert_eq!(int(Some(&json!("12"))), Ok(Some(12)));
        assert_eq!(int(None), Ok(None));
    }

    #[test]
    fn strings_keep_text_and_number_spelling() {
        assert_eq!(string(Some(&json!(""))), Ok(Some(String::new())));
        assert_eq!(string(Some(&json!(" x "))), Ok(Some(" x ".into())));
        assert_eq!(string(Some(&raw("1.50"))), Ok(Some("1.50".into())));
        assert_eq!(string(Some(&json!({"a": 1}))), Err(TypeError));
        assert_eq!(string(Some(&Value::Null)), Ok(None));
    }

    #[test]
    fn decimals_accept_text_and_refuse_other_types() {
        let text = |value: &Value| decimal(Some(value)).unwrap().unwrap().to_string();
        assert_eq!(text(&json!(" 1.5 ")), "1.5");
        assert_eq!(text(&json!("1E-2")), "0.01");
        assert_eq!(text(&json!("-0.00")), "0.00");
        assert_eq!(text(&raw("100")), "100");
        assert_eq!(decimal(Some(&json!(""))), Ok(None));
        assert_eq!(decimal(None), Ok(None));
        assert_eq!(decimal(Some(&json!(true))), Err(TypeError));
        assert_eq!(decimal(Some(&json!([]))), Err(TypeError));
        assert_eq!(decimal(Some(&json!("1,5"))), Err(TypeError));
        assert_eq!(parse_decimal(""), Err(TypeError));
        assert_eq!(parse_decimal("NaN"), Err(TypeError));
    }

    #[test]
    fn loose_uuid_masks_wide_groups_and_refuses_bad_input() {
        // Each group is masked to its width: a nine-digit first group loses its top digit.
        assert_eq!(
            parse_loose_uuid("100000001-0-0-0-0").unwrap().to_string(),
            "00000001-0000-0000-0000-000000000000"
        );
        assert_eq!(
            parse_loose_uuid("0-10001-0-0-0").unwrap().to_string(),
            "00000000-0001-0000-0000-000000000000"
        );
        assert_eq!(parse_loose_uuid("0-0-0-0-12345678901234567"), None);
        assert_eq!(parse_loose_uuid(""), None);
        assert_eq!(parse_loose_uuid("+1-2-3-4-5"), None);
        assert_eq!(parse_loose_uuid("1-2-3-4- 5"), None);
        assert_eq!(parse_loose_uuid("1-2-3-4-é"), None);
    }
}
