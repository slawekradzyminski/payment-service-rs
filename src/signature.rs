//! Signs result notifications: `X-Payment-Signature: t=<epochSeconds>,v1=<hex>` where
//! `hex = HMAC-SHA256(PAYMENT_WEBHOOK_SECRET, t + "." + rawBody)`. The backend rejects timestamps
//! more than five minutes away, so every delivery attempt is signed afresh.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

#[derive(Clone)]
pub struct Signature {
    secret: Vec<u8>,
}

impl std::fmt::Debug for Signature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signature(***)")
    }
}

impl Signature {
    #[must_use]
    pub fn new(webhook_secret: &str) -> Self {
        Self {
            secret: webhook_secret.as_bytes().to_vec(),
        }
    }

    /// The header value for `raw_body`, timestamped `epoch_seconds`.
    #[must_use]
    pub fn header(&self, epoch_seconds: i64, raw_body: &str) -> String {
        format!(
            "t={epoch_seconds},v1={}",
            self.hmac_hex(&format!("{epoch_seconds}.{raw_body}"))
        )
    }

    /// Hex HMAC-SHA256 of `data` with the webhook secret (request fingerprints use it too).
    ///
    /// # Panics
    /// Never: HMAC accepts keys of any length.
    #[must_use]
    pub fn hmac_hex(&self, data: &str) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC takes any key length");
        mac.update(data.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_an_independently_computed_vector() {
        // printf '%s' '1700000000.{"a":1}' | openssl dgst -sha256 -hmac 'test-webhook-secret'
        assert_eq!(
            Signature::new("test-webhook-secret").header(1_700_000_000, r#"{"a":1}"#),
            "t=1700000000,v1=c18e333538ce0ac3cd5677cc3fa0c44ce473c3e17a3861255ca2f1e96ac6b27e"
        );
    }

    #[test]
    fn the_timestamp_and_every_body_byte_are_covered() {
        let signature = Signature::new("s");
        let base = signature.header(1, r#"{"a":1}"#);
        assert!(signature.header(2, r#"{"a":1}"#).starts_with("t=2,v1="));
        assert_ne!(signature.header(2, r#"{"a":1}"#)[4..], base[4..]);
        assert_ne!(signature.header(1, r#"{"a":2}"#), base);
        assert_ne!(Signature::new("t").header(1, r#"{"a":1}"#), base);
    }

    #[test]
    fn the_hmac_matches_an_openssl_vector() {
        // printf '%s' 'abc' | openssl dgst -sha256 -hmac 'key'
        assert_eq!(
            Signature::new("key").hmac_hex("abc"),
            "9c196e32dc0175f86f4b1cb89289d6619de6bee699e4c378e68309ed97a1a6ab"
        );
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let signature = Signature::new("top-secret");
        assert_eq!(format!("{signature:?}"), "Signature(***)");
    }

    #[test]
    fn any_key_and_body_are_signed_with_a_64_digit_hex_mac() {
        for (secret, body) in [("", ""), ("ключ", "zażółć"), (&"k".repeat(200)[..], "{}")] {
            let header = Signature::new(secret).header(-1, body);
            let mac = header.strip_prefix("t=-1,v1=").unwrap();
            assert_eq!(mac.len(), 64);
            assert!(
                mac.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
        }
    }

    #[test]
    fn the_header_signs_timestamp_dot_body() {
        let signature = Signature::new("s");
        let header = signature.header(1_700_000_000, "body");
        assert_eq!(
            header,
            format!("t=1700000000,v1={}", signature.hmac_hex("1700000000.body"))
        );
    }
}
