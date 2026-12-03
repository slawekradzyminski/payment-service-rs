//! Request bodies and parameters: lenient binding, validation per field, and stable error bodies,
//! field names and messages.

use std::collections::BTreeMap;

use axum::http::{HeaderMap, StatusCode, header};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::bugs::Bug;
use crate::error::{ApiError, MALFORMED_JSON};
use crate::lenient;
use crate::model::PaymentStatus;
use crate::payments::{Card, CreatePayment};

fn malformed() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, MALFORMED_JSON)
}

/// A JSON request body: 415 for a content type other than JSON (or a
/// non-empty body without one), 400 "Malformed JSON request" for an empty or unreadable body.
///
/// # Errors
/// As described.
pub fn json_body(headers: &HeaderMap, body: &[u8]) -> Result<Map<String, Value>, ApiError> {
    match headers.get(header::CONTENT_TYPE) {
        None if body.is_empty() => return Err(malformed()),
        None => return Err(ApiError::UnsupportedMediaType),
        Some(value) => {
            let media = value
                .to_str()
                .map_err(|_| ApiError::UnsupportedMediaType)?
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let json = media == "application/json"
                || media
                    .strip_prefix("application/")
                    .is_some_and(|subtype| subtype.ends_with("+json"));
            if !json {
                return Err(ApiError::UnsupportedMediaType);
            }
        }
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(malformed()),
    }
}

/// Blank after trimming control characters and ASCII spaces (`<= U+0020`); other whitespace counts.
fn blank(text: &str) -> bool {
    text.chars().all(|c| c <= ' ')
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `^[0-9][0-9 -]{10,36}[0-9]$`.
fn card_number_shape(number: &str) -> bool {
    let bytes = number.as_bytes();
    (12..=38).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_digit)
        && bytes.last().is_some_and(u8::is_ascii_digit)
        && bytes
            .iter()
            .all(|b| b.is_ascii_digit() || *b == b' ' || *b == b'-')
}

/// `^[0-9]{3,4}$`.
fn cvc_shape(cvc: &str) -> bool {
    // Bug mode B36.
    if crate::bugs::on(Bug::B36) {
        return (3..=3).contains(&cvc.len()) && cvc.bytes().all(|b| b.is_ascii_digit());
    }
    (3..=4).contains(&cvc.len()) && cvc.bytes().all(|b| b.is_ascii_digit())
}

struct RawCard {
    number: Option<String>,
    expiry_month: Option<i32>,
    expiry_year: Option<i32>,
    cvc: Option<String>,
    holder_name: Option<String>,
}

/// The create-payment body: binding errors are "Malformed JSON request", constraint
/// violations a map of field paths (`card.number`) to messages.
///
/// # Errors
/// As described.
pub fn create_payment(body: &Map<String, Value>) -> Result<CreatePayment, ApiError> {
    let order_id = lenient::long(body.get("orderId")).map_err(|_| malformed())?;
    let card = match body.get("card") {
        None | Some(Value::Null) => None,
        Some(Value::Object(card)) => {
            let text = |name: &str| lenient::string(card.get(name)).map_err(|_| malformed());
            let int = |name: &str| lenient::int(card.get(name)).map_err(|_| malformed());
            Some(RawCard {
                number: text("number")?,
                expiry_month: int("expiryMonth")?,
                expiry_year: int("expiryYear")?,
                cvc: text("cvc")?,
                holder_name: text("holderName")?,
            })
        }
        Some(_) => return Err(malformed()),
    };

    let mut errors = BTreeMap::new();
    let mut error = |field: &str, message: &str| {
        errors.insert(field.to_owned(), message.to_owned());
    };
    match order_id {
        None => error("orderId", "Order id is required"),
        Some(id) if id <= 0 => error("orderId", "Order id must be positive"),
        Some(_) => {}
    }
    match &card {
        None => error("card", "Card is required"),
        Some(card) => {
            match card.number.as_deref() {
                None => error("card.number", "Card number is required"),
                Some(number) if blank(number) => error("card.number", "Card number is required"),
                Some(number) if !card_number_shape(number) => {
                    error("card.number", "Card number must contain 12-19 digits");
                }
                Some(_) => {}
            }
            match card.expiry_month {
                None => error("card.expiryMonth", "Expiry month is required"),
                Some(month) if !(1..=12).contains(&month) => {
                    error("card.expiryMonth", "Expiry month must be between 1 and 12");
                }
                Some(_) => {}
            }
            match card.expiry_year {
                None => error("card.expiryYear", "Expiry year is required"),
                Some(year) if !(2000..=2099).contains(&year) => {
                    error("card.expiryYear", "Expiry year must be a four-digit year");
                }
                Some(_) => {}
            }
            match card.cvc.as_deref() {
                None => error("card.cvc", "CVC is required"),
                Some(cvc) if blank(cvc) => error("card.cvc", "CVC is required"),
                Some(cvc) if !cvc_shape(cvc) => error("card.cvc", "CVC must be 3 or 4 digits"),
                Some(_) => {}
            }
            match card.holder_name.as_deref() {
                None => error("card.holderName", "Holder name is required"),
                Some(name) if blank(name) => error("card.holderName", "Holder name is required"),
                Some(name) if utf16_len(name) > 100 => {
                    error(
                        "card.holderName",
                        "Holder name must be at most 100 characters",
                    );
                }
                Some(_) => {}
            }
        }
    }
    if !errors.is_empty() {
        return Err(ApiError::Fields(errors));
    }
    let (Some(order_id), Some(card)) = (order_id, card) else {
        return Err(malformed());
    };
    Ok(CreatePayment {
        order_id,
        card: Card {
            number: card.number.unwrap_or_default(),
            expiry_month: card.expiry_month.unwrap_or_default(),
            expiry_year: card.expiry_year.unwrap_or_default(),
            cvc: card.cvc.unwrap_or_default(),
            holder_name: card.holder_name.unwrap_or_default(),
        },
    })
}

/// `ThreeDsDto`: the challenge answer.
///
/// # Errors
/// As [`create_payment`].
pub fn three_ds_code(body: &Map<String, Value>) -> Result<String, ApiError> {
    let code = lenient::string(body.get("code")).map_err(|_| malformed())?;
    let message = match code.as_deref() {
        None => Some("Code is required"),
        Some(code) if blank(code) => Some("Code is required"),
        Some(code) if utf16_len(code) > 32 => Some("Code must be at most 32 characters"),
        Some(_) => None,
    };
    if let Some(message) = message {
        return Err(ApiError::Fields(BTreeMap::from([(
            "code".to_owned(),
            message.to_owned(),
        )])));
    }
    Ok(code.unwrap_or_default())
}

fn invalid_value(name: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, format!("Invalid value for {name}"))
}

/// A `UUID` path variable, trimmed and parsed loosely ([`lenient::parse_loose_uuid`]).
///
/// # Errors
/// 400 "Invalid value for {name}".
pub fn uuid_path(value: &str, name: &str) -> Result<Uuid, ApiError> {
    lenient::parse_loose_uuid(value.trim()).ok_or_else(|| invalid_value(name))
}

/// A `Long` path variable.
///
/// # Errors
/// 400 "Invalid value for {name}".
pub fn long_path(value: &str, name: &str) -> Result<i64, ApiError> {
    parse_integer_param(value.trim()).ok_or_else(|| invalid_value(name))
}

/// An integer parameter: decimal with an optional sign, or hex with `0x`, `0X` or `#`.
fn parse_integer_param(text: &str) -> Option<i64> {
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let hex = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .or_else(|| digits.strip_prefix('#'));
    let magnitude = match hex {
        Some(hex) if !hex.is_empty() && !hex.starts_with(['+', '-']) => {
            i128::from_str_radix(hex, 16).ok()?
        }
        None if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            digits.parse::<i128>().ok()?
        }
        _ => return None,
    };
    i64::try_from(if negative { -magnitude } else { magnitude }).ok()
}

/// The admin list's query parameters.
#[derive(Debug, PartialEq, Eq)]
pub struct AdminQuery {
    pub status: Option<PaymentStatus>,
    pub page: i64,
    pub size: i64,
}

/// `status` (exact enum name), `page` (default 0, negative clamped to 0) and `size` (default
/// 20, clamped to 1-100). A repeated parameter binds its first value.
///
/// # Errors
/// 400 "Invalid value for {name}".
pub fn admin_query(pairs: &[(String, String)]) -> Result<AdminQuery, ApiError> {
    // A repeated parameter binds its first value.
    let value = |name: &str| -> Option<String> {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let status = match value("status").map(|s| s.trim().to_owned()) {
        None => None,
        Some(name) if name.is_empty() => None,
        Some(name) => Some(PaymentStatus::parse(&name).ok_or_else(|| invalid_value("status"))?),
    };
    let int = |name: &str, default: i64| -> Result<i64, ApiError> {
        match value(name).map(|s| s.trim().to_owned()) {
            None => Ok(default),
            Some(text) if text.is_empty() => Ok(default),
            Some(text) => parse_integer_param(&text)
                .filter(|n| i32::try_from(*n).is_ok())
                .ok_or_else(|| invalid_value(name)),
        }
    };
    let page = int("page", 0)?.max(0);
    let size = int("size", 20)?.clamp(1, 100);
    Ok(AdminQuery { status, page, size })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    fn object(value: &Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn fields(error: ApiError) -> BTreeMap<String, String> {
        match error {
            ApiError::Fields(fields) => fields,
            other => panic!("expected field errors, got {other:?}"),
        }
    }

    #[test]
    fn missing_card_and_order_are_required() {
        let errors = fields(create_payment(&object(&json!({}))).unwrap_err());
        assert_eq!(errors["orderId"], "Order id is required");
        assert_eq!(errors["card"], "Card is required");
    }

    #[test]
    fn body_validation_errors_are_reported_per_field() {
        let errors = fields(
            create_payment(&object(&json!({"orderId": 0, "card": {"number": "", "expiryMonth": 13, "expiryYear": 99, "cvc": "12a", "holderName": " "}})))
                .unwrap_err(),
        );
        assert_eq!(errors["orderId"], "Order id must be positive");
        assert_eq!(errors["card.number"], "Card number is required");
        assert_eq!(
            errors["card.expiryMonth"],
            "Expiry month must be between 1 and 12"
        );
        assert_eq!(
            errors["card.expiryYear"],
            "Expiry year must be a four-digit year"
        );
        assert_eq!(errors["card.cvc"], "CVC must be 3 or 4 digits");
        assert_eq!(errors["card.holderName"], "Holder name is required");
        let errors = fields(
            create_payment(&object(&json!({"orderId": 1, "card": {"number": "4242", "expiryMonth": 1, "expiryYear": 2030, "cvc": "123", "holderName": "x".repeat(101)}})))
                .unwrap_err(),
        );
        assert_eq!(
            errors["card.number"],
            "Card number must contain 12-19 digits"
        );
        assert_eq!(
            errors["card.holderName"],
            "Holder name must be at most 100 characters"
        );
    }

    #[test]
    fn lenient_coercions_are_accepted_and_type_errors_are_malformed() {
        let ok = create_payment(&object(&json!({"orderId": "112", "card": {"number": 4_242_424_242_424_242_i64, "expiryMonth": "12", "expiryYear": 2035.7, "cvc": 987, "holderName": "P", "extra": 1}}))).unwrap();
        assert_eq!(
            (ok.order_id, ok.card.expiry_year, ok.card.cvc.as_str()),
            (112, 2035, "987")
        );
        for body in [
            json!({"orderId": "abc"}),
            json!({"orderId": 1, "card": {"expiryMonth": true}}),
            json!({"orderId": 1, "card": "x"}),
            json!({"orderId": {}, "card": null}),
        ] {
            assert_eq!(
                create_payment(&object(&body)).unwrap_err(),
                ApiError::new(StatusCode::BAD_REQUEST, MALFORMED_JSON),
                "{body}"
            );
        }
    }

    #[test]
    fn only_json_bodies_are_read() {
        let mut headers = HeaderMap::new();
        assert_eq!(json_body(&headers, b"").unwrap_err(), malformed());
        assert_eq!(
            json_body(&headers, b"{}").unwrap_err(),
            ApiError::UnsupportedMediaType
        );
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert_eq!(
            json_body(&headers, b"{}").unwrap_err(),
            ApiError::UnsupportedMediaType
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=UTF-8"),
        );
        assert!(json_body(&headers, b"{}").is_ok());
        assert_eq!(json_body(&headers, b"").unwrap_err(), malformed());
        assert_eq!(json_body(&headers, b"[]").unwrap_err(), malformed());
        assert_eq!(json_body(&headers, b"null").unwrap_err(), malformed());
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/merge-patch+json"),
        );
        assert!(json_body(&headers, b"{}").is_ok());
    }

    #[test]
    fn the_code_is_required_and_short() {
        assert_eq!(
            three_ds_code(&object(&json!({"code": 123_456}))).unwrap(),
            "123456"
        );
        assert_eq!(
            fields(three_ds_code(&object(&json!({}))).unwrap_err())["code"],
            "Code is required"
        );
        assert_eq!(
            fields(three_ds_code(&object(&json!({"code": "1".repeat(33)}))).unwrap_err())["code"],
            "Code must be at most 32 characters"
        );
    }

    #[test]
    fn path_variables_are_trimmed_and_converted() {
        assert!(uuid_path("00000000-0000-0000-0000-000000000001", "id").is_ok());
        assert_eq!(uuid_path("abc", "id").unwrap_err(), invalid_value("id"));
        assert_eq!(long_path("42", "orderId").unwrap(), 42);
        assert_eq!(long_path("+42", "orderId").unwrap(), 42);
        assert_eq!(long_path("0x10", "orderId").unwrap(), 16);
        assert_eq!(
            long_path("4.2", "orderId").unwrap_err(),
            invalid_value("orderId")
        );
    }

    #[test]
    fn admin_paging_is_clamped_and_status_must_be_exact() {
        let q = |pairs: &[(&str, &str)]| {
            admin_query(
                &pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            q(&[]).unwrap(),
            AdminQuery {
                status: None,
                page: 0,
                size: 20
            }
        );
        assert_eq!(
            q(&[("page", "-3"), ("size", "1000")]).unwrap(),
            AdminQuery {
                status: None,
                page: 0,
                size: 100
            }
        );
        assert_eq!(q(&[("size", "0")]).unwrap().size, 1);
        assert_eq!(
            q(&[("status", " CAPTURED ")]).unwrap().status,
            Some(PaymentStatus::Captured)
        );
        assert_eq!(q(&[("status", "")]).unwrap().status, None);
        assert_eq!(
            q(&[("status", "captured")]).unwrap_err(),
            invalid_value("status")
        );
        assert_eq!(q(&[("page", "x")]).unwrap_err(), invalid_value("page"));
        assert_eq!(
            q(&[("page", "99999999999")]).unwrap_err(),
            invalid_value("page")
        );
        assert_eq!(q(&[("page", "1"), ("page", "2")]).unwrap().page, 1);
    }

    fn valid_body() -> Value {
        json!({"orderId": 7, "card": {"number": "4242 4242 4242 4242", "expiryMonth": 12, "expiryYear": 2030, "cvc": "123", "holderName": "Jan"}})
    }

    fn with_card(field: &str, value: Value) -> Map<String, Value> {
        let mut body = valid_body();
        body["card"][field] = value;
        object(&body)
    }

    fn card_error(field: &str, value: Value) -> Option<String> {
        match create_payment(&with_card(field, value)) {
            Ok(_) => None,
            Err(error) => fields(error).get(&format!("card.{field}")).cloned(),
        }
    }

    #[test]
    fn a_valid_body_keeps_the_card_as_typed() {
        let request = create_payment(&object(&valid_body())).unwrap();
        assert_eq!(request.order_id, 7);
        assert_eq!(request.card.number, "4242 4242 4242 4242");
        assert_eq!(
            (request.card.expiry_month, request.card.expiry_year),
            (12, 2030)
        );
        assert_eq!(request.card.holder_name, "Jan");
    }

    #[test]
    fn negative_and_huge_order_ids() {
        let mut body = valid_body();
        body["orderId"] = json!(-1);
        assert_eq!(
            fields(create_payment(&object(&body)).unwrap_err())["orderId"],
            "Order id must be positive"
        );
        body["orderId"] = json!(i64::MAX);
        assert_eq!(create_payment(&object(&body)).unwrap().order_id, i64::MAX);
        body["orderId"] = json!("9223372036854775808");
        assert_eq!(create_payment(&object(&body)).unwrap_err(), malformed());
    }

    #[test]
    fn an_expiry_month_beyond_32_bits_is_malformed() {
        assert_eq!(
            create_payment(&with_card("expiryMonth", json!(2_147_483_648_i64))).unwrap_err(),
            malformed()
        );
    }

    #[test]
    fn expiry_bounds_are_inclusive() {
        assert_eq!(card_error("expiryMonth", json!(1)), None);
        assert_eq!(card_error("expiryMonth", json!(12)), None);
        assert!(card_error("expiryMonth", json!(0)).is_some());
        assert!(card_error("expiryMonth", json!(-1)).is_some());
        assert_eq!(card_error("expiryYear", json!(2000)), None);
        assert_eq!(card_error("expiryYear", json!(2099)), None);
        assert!(card_error("expiryYear", json!(1999)).is_some());
        assert!(card_error("expiryYear", json!(2100)).is_some());
        assert_eq!(
            card_error("expiryYear", Value::Null).as_deref(),
            Some("Expiry year is required")
        );
        assert_eq!(
            card_error("expiryMonth", json!("")).as_deref(),
            Some("Expiry month is required")
        );
    }

    #[test]
    fn card_number_shape_boundaries() {
        assert_eq!(card_error("number", json!("424242424242")), None);
        assert_eq!(
            card_error("number", json!("42424242424")).as_deref(),
            Some("Card number must contain 12-19 digits")
        );
        // Separators count towards the 12-38 characters; the digit count is Luhn's business.
        assert_eq!(card_error("number", json!("4242-4242-4242")), None);
        let longest = format!("4{}2", " ".repeat(36));
        assert_eq!(card_error("number", json!(longest)), None);
        let too_long = format!("4{}2", " ".repeat(37));
        assert!(card_error("number", json!(too_long)).is_some());
        assert!(card_error("number", json!("-424242424242")).is_some());
        assert!(card_error("number", json!("424242424242-")).is_some());
        assert!(card_error("number", json!("4242_4242_4242")).is_some());
        assert!(card_error("number", json!("４２４２４２４２４２４２")).is_some());
        assert_eq!(
            card_error("number", json!("   ")).as_deref(),
            Some("Card number is required")
        );
    }

    #[test]
    fn cvc_shape_boundaries() {
        assert_eq!(card_error("cvc", json!("1234")), None);
        assert_eq!(card_error("cvc", json!(1234)), None);
        for bad in ["12", "12345", " 123", "12 3", "１２３"] {
            assert_eq!(
                card_error("cvc", json!(bad)).as_deref(),
                Some("CVC must be 3 or 4 digits"),
                "{bad}"
            );
        }
        assert_eq!(
            card_error("cvc", json!("\t")).as_deref(),
            Some("CVC is required")
        );
    }

    #[test]
    fn blank_trims_ascii_only_so_a_no_break_space_is_not_blank() {
        assert_eq!(
            card_error("holderName", json!("\t\n\r ")).as_deref(),
            Some("Holder name is required")
        );
        assert_eq!(card_error("holderName", json!("\u{a0}")), None);
        assert_eq!(
            card_error("holderName", json!("\u{1}")).as_deref(),
            Some("Holder name is required")
        );
    }

    #[test]
    fn holder_name_length_counts_utf16_units() {
        assert_eq!(card_error("holderName", json!("é".repeat(100))), None);
        assert_eq!(card_error("holderName", json!("😀".repeat(50))), None);
        assert_eq!(
            card_error("holderName", json!("😀".repeat(51))).as_deref(),
            Some("Holder name must be at most 100 characters")
        );
        assert_eq!(card_error("holderName", json!(true)), None);
    }

    #[test]
    fn a_missing_order_id_and_bad_card_fields_are_reported_together() {
        let mut body = valid_body();
        body.as_object_mut().unwrap().remove("orderId");
        body["card"]["cvc"] = json!("x");
        let errors = fields(create_payment(&object(&body)).unwrap_err());
        assert_eq!(
            errors.keys().collect::<Vec<_>>(),
            vec!["card.cvc", "orderId"]
        );
    }

    #[test]
    fn a_card_array_or_number_is_malformed() {
        for card in [json!([]), json!(1), json!(true)] {
            let mut body = valid_body();
            body["card"] = card;
            assert_eq!(create_payment(&object(&body)).unwrap_err(), malformed());
        }
        assert_eq!(
            create_payment(&with_card("holderName", json!({"a": 1}))).unwrap_err(),
            malformed()
        );
    }

    #[test]
    fn three_ds_code_boundaries() {
        assert_eq!(
            three_ds_code(&object(&json!({"code": "1".repeat(32)}))).unwrap(),
            "1".repeat(32)
        );
        assert_eq!(
            three_ds_code(&object(&json!({"code": true}))).unwrap(),
            "true"
        );
        for blank in [json!(null), json!(""), json!("  ")] {
            assert_eq!(
                fields(three_ds_code(&object(&json!({"code": blank}))).unwrap_err())["code"],
                "Code is required"
            );
        }
        assert_eq!(
            three_ds_code(&object(&json!({"code": ["123456"]}))).unwrap_err(),
            malformed()
        );
        // 16 emoji are 32 UTF-16 units; 17 are too many.
        assert!(three_ds_code(&object(&json!({"code": "😀".repeat(16)}))).is_ok());
        assert!(three_ds_code(&object(&json!({"code": "😀".repeat(17)}))).is_err());
    }

    #[test]
    fn json_media_types_are_matched_case_insensitively_by_subtype() {
        let with = |content_type: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            json_body(&headers, b"{\"a\":1}")
        };
        assert!(with("APPLICATION/JSON").is_ok());
        assert!(with(" application/json ;charset=utf-8").is_ok());
        assert!(with("application/problem+json").is_ok());
        for refused in [
            "text/json",
            "application/jsonx",
            "application/x-json",
            "application/xml",
            "",
        ] {
            assert_eq!(
                with(refused).unwrap_err(),
                ApiError::UnsupportedMediaType,
                "{refused}"
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_bytes(b"application/json\xff").unwrap(),
        );
        assert_eq!(
            json_body(&headers, b"{}").unwrap_err(),
            ApiError::UnsupportedMediaType
        );
    }

    #[test]
    fn unreadable_json_is_malformed() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        for body in [&b"{"[..], b"{\"a\":}", b"\"text\"", b"1", b"\xff\xfe"] {
            assert_eq!(json_body(&headers, body).unwrap_err(), malformed());
        }
        assert_eq!(
            json_body(&headers, "{\"name\":\"Zoë\"}".as_bytes()).unwrap()["name"],
            "Zoë"
        );
    }

    #[test]
    fn long_path_variables_accept_signs_and_hex() {
        let ok = |text: &str| long_path(text, "orderId").unwrap();
        assert_eq!(ok(" 7 "), 7);
        assert_eq!(ok("#ff"), 255);
        assert_eq!(ok("0X1f"), 31);
        assert_eq!(ok("-0x10"), -16);
        assert_eq!(ok("-9223372036854775808"), i64::MIN);
        assert_eq!(ok("-0x8000000000000000"), i64::MIN);
        assert_eq!(ok("007"), 7);
        for bad in [
            "",
            "0x",
            "#",
            "0x-1",
            "0x+1",
            "+-1",
            "--1",
            "9223372036854775808",
            "0x8000000000000000",
            "0x1000000000000000000000000000000000",
            "１２",
            "1_000",
        ] {
            assert_eq!(
                long_path(bad, "orderId").unwrap_err(),
                ApiError::new(StatusCode::BAD_REQUEST, "Invalid value for orderId"),
                "{bad}"
            );
        }
    }

    #[test]
    fn uuid_path_variables_are_trimmed_and_may_use_short_groups() {
        assert_eq!(
            uuid_path(" 1-2-3-4-5 ", "id").unwrap().to_string(),
            "00000001-0002-0003-0004-000000000005"
        );
        assert_eq!(
            uuid_path("", "paymentId").unwrap_err(),
            ApiError::new(StatusCode::BAD_REQUEST, "Invalid value for paymentId")
        );
    }

    #[test]
    fn admin_query_numbers_accept_signs_and_hex_within_32_bits() {
        let q = |pairs: &[(&str, &str)]| {
            admin_query(
                &pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(q(&[("size", "0x14")]).unwrap().size, 20);
        assert_eq!(q(&[("page", "+3")]).unwrap().page, 3);
        assert_eq!(q(&[("size", "-5")]).unwrap().size, 1);
        assert_eq!(q(&[("size", " ")]).unwrap().size, 20);
        assert_eq!(q(&[("size", "2147483647")]).unwrap().size, 100);
        assert_eq!(
            q(&[("size", "2147483648")]).unwrap_err(),
            invalid_value("size")
        );
        assert_eq!(
            q(&[("page", "-2147483649")]).unwrap_err(),
            invalid_value("page")
        );
        assert_eq!(
            q(&[("status", "VOIDED"), ("status", "nope")])
                .unwrap()
                .status,
            Some(PaymentStatus::Voided)
        );
        assert_eq!(q(&[("status", " ")]).unwrap().status, None);
        assert_eq!(q(&[("Status", "nope")]).unwrap().status, None);
    }

    #[test]
    fn bug_mode_b36() {
        crate::bugs::with_mode(true, || {
            assert_eq!(
                card_error("cvc", json!("1234")).as_deref(),
                Some("CVC must be 3 or 4 digits")
            );
            assert_eq!(card_error("cvc", json!("123")), None);
        });
    }
}
