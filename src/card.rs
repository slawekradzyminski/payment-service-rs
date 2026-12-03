//! Card-number arithmetic (`CardChecks`) and the simulated card provider (`FakeCardProvider`).
//! The outcome depends only on the card number; the number and CVC are never stored or logged.

use axum::http::StatusCode;
use chrono::{Datelike, NaiveDate};

use crate::bugs::Bug;
use crate::error::ApiError;
use crate::model::CardBrand;

pub const THREE_DS_CODE: &str = "123456";
pub const CARD_DECLINED: &str = "CARD_DECLINED";
pub const INSUFFICIENT_FUNDS: &str = "INSUFFICIENT_FUNDS";
pub const THREE_DS_FAILED: &str = "THREE_DS_FAILED";
pub const PROVIDER_TIMEOUT: &str = "PROVIDER_TIMEOUT";
pub const THREE_DS_EXPIRED: &str = "THREE_DS_EXPIRED";

const INVALID_NUMBER: &str = "Card number is invalid";
const EXPIRED: &str = "Card has expired";

/// The digits of a number typed with optional spaces or dashes.
#[must_use]
pub fn digits(number: &str) -> String {
    number.chars().filter(|c| *c != ' ' && *c != '-').collect()
}

/// True for 12-19 digits whose Luhn checksum is valid.
#[must_use]
pub fn is_valid_number(digits: &str) -> bool {
    (12..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) && luhn(digits)
}

fn luhn(digits: &str) -> bool {
    let sum: u32 = digits
        .bytes()
        .rev()
        .enumerate()
        .map(|(index, byte)| {
            let digit = u32::from(byte - b'0');
            if index % 2 == 1 {
                let doubled = digit * 2;
                if doubled > 9 { doubled - 9 } else { doubled }
            } else {
                digit
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// VISA (4), MASTERCARD (51-55, 2221-2720), AMEX (34, 37), otherwise OTHER.
#[must_use]
pub fn brand(digits: &str) -> CardBrand {
    if digits.starts_with('4') {
        return CardBrand::Visa;
    }
    if digits.starts_with("34") || digits.starts_with("37") {
        return CardBrand::Amex;
    }
    let prefix = |length: usize| -> Option<u32> { digits.get(..length)?.parse().ok() };
    if prefix(2).is_some_and(|two| (51..=55).contains(&two))
        || prefix(4).is_some_and(|four| (2221..=2720).contains(&four))
    {
        return CardBrand::Mastercard;
    }
    CardBrand::Other
}

/// The last four digits (the number is at least 12 digits once validated).
#[must_use]
pub fn last4(digits: &str) -> String {
    digits[digits.len().saturating_sub(4)..].to_owned()
}

/// How a payment proceeds after the provider's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Captured immediately.
    Captured,
    /// Declined immediately with the decision's failure code.
    Failed,
    /// Waits for a 3-D Secure challenge.
    RequiresAction,
    /// `PROCESSING`, captured when the settlement delay has passed.
    Settles,
    /// `PROCESSING`, fails with `PROVIDER_TIMEOUT` when the settlement delay has passed.
    TimesOut,
}

/// The provider's answer for one card: what is stored about it and how the payment proceeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub brand: CardBrand,
    pub last4: String,
    pub outcome: Outcome,
    pub failure_code: Option<&'static str>,
    /// The result notification is delivered twice with the same requestId.
    pub notify_twice: bool,
}

fn behaviour(digits: &str) -> (Outcome, Option<&'static str>, bool) {
    // Bug mode B37.
    if crate::bugs::on(Bug::B37) && digits == "4000000000009995" {
        return (Outcome::Captured, None, false);
    }
    match digits {
        "4000000000000002" => (Outcome::Failed, Some(CARD_DECLINED), false),
        "4000000000009995" => (Outcome::Failed, Some(INSUFFICIENT_FUNDS), false),
        "4000000000003220" => (Outcome::RequiresAction, None, false),
        "4000000000000077" => (Outcome::Settles, None, false),
        "4000000000000119" => (Outcome::TimesOut, None, false),
        "4000000000000259" => (Outcome::Captured, None, true),
        _ => (Outcome::Captured, None, false),
    }
}

/// Checks the card and decides the simulated outcome; `today` is the payment clock's local date.
///
/// # Errors
/// 400 for a Luhn-invalid number (checked first) or an expired card.
pub fn authorize(
    number: &str,
    expiry_month: u32,
    expiry_year: i32,
    today: NaiveDate,
) -> Result<Decision, ApiError> {
    let digits = digits(number);
    if !is_valid_number(&digits) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, INVALID_NUMBER));
    }
    if is_expired(expiry_month, expiry_year, today) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, EXPIRED));
    }
    let (outcome, failure_code, notify_twice) = behaviour(&digits);
    Ok(Decision {
        brand: brand(&digits),
        last4: last4(&digits),
        outcome,
        failure_code,
        notify_twice,
    })
}

/// A card is valid through the last day of its expiry month.
#[must_use]
pub fn is_expired(month: u32, year: i32, today: NaiveDate) -> bool {
    // Bug mode B35.
    if crate::bugs::on(Bug::B35) {
        return (year, month) <= (today.year(), today.month());
    }
    (year, month) < (today.year(), today.month())
}

/// Whether a 3-D Secure answer approves the payment.
#[must_use]
pub fn three_ds_approved(code: &str) -> bool {
    // Bug mode B38.
    if crate::bugs::on(Bug::B38) {
        return code.chars().count() == THREE_DS_CODE.len();
    }
    code == THREE_DS_CODE
}

/// Customer-facing text for a failure code.
#[must_use]
pub fn failure_message(failure_code: &str) -> &'static str {
    match failure_code {
        CARD_DECLINED => "Your card was declined",
        INSUFFICIENT_FUNDS => "Your card has insufficient funds",
        THREE_DS_FAILED => "3-D Secure authentication failed",
        PROVIDER_TIMEOUT => "The payment provider did not respond in time",
        THREE_DS_EXPIRED => "3-D Secure was not completed in time",
        _ => "The payment failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn luhn_doubles_every_second_digit_from_the_right() {
        assert!(is_valid_number("4242424242424242"));
        assert!(is_valid_number("378282246310005"));
        assert!(!is_valid_number("4242424242424241"));
        assert!(is_valid_number("4000000000003220"));
    }

    #[test]
    fn length_must_be_twelve_to_nineteen_digits() {
        assert!(!is_valid_number("42424242424")); // 11
        assert!(is_valid_number("000000000000")); // 12 zeros: Luhn-valid
        assert!(!is_valid_number(&"0".repeat(20)));
        assert!(!is_valid_number("4242a24242424242"));
    }

    #[test]
    fn spaces_and_dashes_are_ignored() {
        assert_eq!(digits("4242 4242-4242 4242"), "4242424242424242");
    }

    #[test]
    fn brands_follow_the_prefix_and_short_numbers_do_not_break_detection() {
        assert_eq!(brand("4242"), CardBrand::Visa);
        assert_eq!(brand("5555555555554444"), CardBrand::Mastercard);
        assert_eq!(brand("2221000000000009"), CardBrand::Mastercard);
        assert_eq!(brand("2720990000000007"), CardBrand::Mastercard);
        assert_eq!(brand("2721000000000000"), CardBrand::Other);
        assert_eq!(brand("378282246310005"), CardBrand::Amex);
        assert_eq!(brand("6011111111111117"), CardBrand::Other);
        assert_eq!(brand("5"), CardBrand::Other);
    }

    #[test]
    fn cards_are_valid_through_the_end_of_the_expiry_month() {
        let today = day(2026, 11, 30);
        assert!(!is_expired(11, 2026, today));
        assert!(is_expired(10, 2026, today));
        assert!(is_expired(12, 2025, today));
        assert!(!is_expired(1, 2027, today));
    }

    #[test]
    fn the_luhn_check_comes_before_the_expiry_check() {
        let error = authorize("4242424242424241", 1, 2000, day(2026, 11, 1)).unwrap_err();
        assert_eq!(
            error,
            ApiError::new(StatusCode::BAD_REQUEST, INVALID_NUMBER)
        );
        let error = authorize("4242424242424242", 1, 2000, day(2026, 11, 1)).unwrap_err();
        assert_eq!(error, ApiError::new(StatusCode::BAD_REQUEST, EXPIRED));
    }

    #[test]
    fn test_cards_choose_the_outcome() {
        let today = day(2026, 1, 1);
        let decide = |number: &str| authorize(number, 12, 2030, today).unwrap();
        assert_eq!(decide("4242 4242 4242 4242").outcome, Outcome::Captured);
        assert_eq!(
            decide("4000 0000 0000 0002").failure_code,
            Some(CARD_DECLINED)
        );
        assert_eq!(
            decide("4000000000009995").failure_code,
            Some(INSUFFICIENT_FUNDS)
        );
        assert_eq!(decide("4000000000003220").outcome, Outcome::RequiresAction);
        assert_eq!(decide("4000000000000077").outcome, Outcome::Settles);
        assert_eq!(decide("4000000000000119").outcome, Outcome::TimesOut);
        assert!(decide("4000000000000259").notify_twice);
        let decision = decide("5555-5555-5555-4444");
        assert_eq!(
            (decision.brand, decision.last4.as_str()),
            (CardBrand::Mastercard, "4444")
        );
    }

    #[test]
    fn only_the_documented_code_passes_three_ds_and_every_failure_has_a_message() {
        assert!(three_ds_approved("123456"));
        assert!(!three_ds_approved("123457") && !three_ds_approved(" 123456"));
        for code in [
            CARD_DECLINED,
            INSUFFICIENT_FUNDS,
            THREE_DS_FAILED,
            PROVIDER_TIMEOUT,
            THREE_DS_EXPIRED,
        ] {
            assert_ne!(failure_message(code), "The payment failed");
        }
        assert_eq!(failure_message("OTHER"), "The payment failed");
    }

    #[test]
    fn nineteen_digits_are_the_longest_valid_number() {
        assert!(is_valid_number("4000000000000000006"));
        assert!(is_valid_number(&"0".repeat(19)));
        assert!(!is_valid_number("4000000000000000005"));
    }

    #[test]
    fn non_ascii_digits_and_other_separators_are_invalid() {
        // Six Arabic-Indic digits are twelve bytes, so only the digit check can refuse them.
        assert!(!is_valid_number("٠٠٠٠٠٠"));
        assert!(!is_valid_number(&digits("4242\t4242 4242 4242")));
        assert!(!is_valid_number(&digits("4242.4242.4242.4242")));
        assert!(!is_valid_number(""));
    }

    #[test]
    fn only_spaces_and_dashes_are_stripped() {
        assert_eq!(digits(" -4-2 "), "42");
        assert_eq!(digits("4242\u{a0}4242"), "4242\u{a0}4242");
        assert_eq!(digits(""), "");
    }

    #[test]
    fn brand_prefix_ranges_are_inclusive() {
        for (prefix, expected) in [
            ("50", CardBrand::Other),
            ("51", CardBrand::Mastercard),
            ("55", CardBrand::Mastercard),
            ("56", CardBrand::Other),
            ("2220", CardBrand::Other),
            ("2221", CardBrand::Mastercard),
            ("2720", CardBrand::Mastercard),
            ("2721", CardBrand::Other),
            ("22", CardBrand::Other),
            ("34", CardBrand::Amex),
            ("35", CardBrand::Other),
            ("37", CardBrand::Amex),
            ("3", CardBrand::Other),
            ("", CardBrand::Other),
        ] {
            assert_eq!(brand(prefix), expected, "{prefix}");
        }
    }

    #[test]
    fn last4_takes_what_is_there() {
        assert_eq!(last4("4242424242424242"), "4242");
        assert_eq!(last4("123"), "123");
        assert_eq!(last4(""), "");
    }

    #[test]
    fn expiry_compares_year_before_month() {
        let today = day(2027, 1, 15);
        assert!(is_expired(12, 2026, today));
        assert!(!is_expired(1, 2027, today));
        assert!(!is_expired(1, 2028, today));
        // A later month of an earlier year is still expired.
        assert!(is_expired(12, 2025, day(2026, 6, 1)));
    }

    #[test]
    fn a_card_expiring_this_month_is_authorized() {
        let decision = authorize("4242424242424242", 11, 2026, day(2026, 11, 30)).unwrap();
        assert_eq!(decision.outcome, Outcome::Captured);
    }

    #[test]
    fn the_decision_carries_brand_and_last_four_for_every_outcome() {
        let today = day(2026, 1, 1);
        let amex = authorize("3700 0000 0000 002", 1, 2030, today).unwrap();
        assert_eq!(
            amex,
            Decision {
                brand: CardBrand::Amex,
                last4: "0002".into(),
                outcome: Outcome::Captured,
                failure_code: None,
                notify_twice: false,
            }
        );
        let declined = authorize("4000-0000-0000-0002", 1, 2030, today).unwrap();
        assert_eq!(
            (declined.brand, declined.last4.as_str(), declined.outcome),
            (CardBrand::Visa, "0002", Outcome::Failed)
        );
        let three_ds = authorize("4000-0000-0000-3220", 1, 2030, today).unwrap();
        assert_eq!(
            (three_ds.outcome, three_ds.failure_code),
            (Outcome::RequiresAction, None)
        );
    }

    #[test]
    fn errors_never_echo_the_card_number() {
        let error = authorize("4242424242424241", 1, 2030, day(2026, 1, 1)).unwrap_err();
        assert!(!error.to_string().contains("4242"), "{error}");
    }

    #[test]
    fn an_empty_three_ds_code_is_refused() {
        assert!(!three_ds_approved(""));
        assert!(!three_ds_approved("1234567"));
    }

    #[test]
    fn failure_messages_are_customer_facing_text() {
        assert_eq!(failure_message(CARD_DECLINED), "Your card was declined");
        assert_eq!(
            failure_message(INSUFFICIENT_FUNDS),
            "Your card has insufficient funds"
        );
        assert_eq!(
            failure_message(THREE_DS_FAILED),
            "3-D Secure authentication failed"
        );
        assert_eq!(
            failure_message(PROVIDER_TIMEOUT),
            "The payment provider did not respond in time"
        );
        assert_eq!(
            failure_message(THREE_DS_EXPIRED),
            "3-D Secure was not completed in time"
        );
        assert_eq!(failure_message(""), "The payment failed");
        assert_eq!(failure_message("card_declined"), "The payment failed");
    }

    #[test]
    fn bug_mode_b35() {
        crate::bugs::with_mode(true, || {
            assert!(is_expired(11, 2026, day(2026, 11, 30)));
            assert!(!is_expired(12, 2026, day(2026, 11, 30)));
            let error = authorize("4242424242424242", 11, 2026, day(2026, 11, 1)).unwrap_err();
            assert_eq!(error, ApiError::new(StatusCode::BAD_REQUEST, EXPIRED));
        });
    }

    #[test]
    fn bug_mode_b37() {
        let decide = |number| {
            crate::bugs::with_mode(true, || {
                authorize(number, 1, 2030, day(2026, 11, 1)).unwrap()
            })
        };
        let decision = decide("4000 0000 0000 9995");
        assert_eq!(decision.outcome, Outcome::Captured);
        assert_eq!(decision.failure_code, None);
        assert_eq!(decide("4000000000000002").failure_code, Some(CARD_DECLINED));
    }

    #[test]
    fn bug_mode_b38() {
        crate::bugs::with_mode(true, || {
            assert!(three_ds_approved("000000") && three_ds_approved("123456"));
            assert!(!three_ds_approved("12345") && !three_ds_approved("1234567"));
        });
    }
}
