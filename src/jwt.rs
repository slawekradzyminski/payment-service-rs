//! Validates the backend's RS256 access tokens with the public keys from its JWKS
//! (`/internal/v1/jwks.json`); this service holds no signing secret. Keys are cached by `kid`;
//! an unknown `kid` refetches them at most once per `JWT_JWKS_REFRESH_INTERVAL` after a successful
//! fetch, so forged kids cannot flood the backend; a failed fetch is retried by the next request. Concurrent requests with a kid not cached yet wait for the one
//! refetch, and a refetch swaps the whole cache at once. Only RS256 is accepted, which also
//! rules out HMAC key-confusion tokens. Roles come from the `auth` claim
//! (`[{"authority": "ROLE_..."}]`, plain strings accepted too). Every token must carry `exp`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::http::StatusCode;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::backend::BackendClient;
use crate::error::ApiError;

pub const INVALID_TOKEN: &str = "Invalid or expired token";
pub const ROLE_ADMIN: &str = "ROLE_ADMIN";
pub const ROLE_CLIENT: &str = "ROLE_CLIENT";

/// Caller identity taken from the access token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub username: String,
    pub roles: Vec<String>,
}

impl Principal {
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.roles.iter().any(|role| role == ROLE_ADMIN)
    }

    #[must_use]
    pub fn has_any_role(&self, roles: &[&str]) -> bool {
        self.roles.iter().any(|role| roles.contains(&role.as_str()))
    }
}

/// Returns the raw token from an `Authorization: Bearer ...` header, or `None`.
#[must_use]
pub fn extract_token(header: Option<&str>) -> Option<&str> {
    header?.strip_prefix("Bearer ")
}

pub struct TokenValidator {
    backend: BackendClient,
    refresh_interval: Duration,
    keys: RwLock<Arc<HashMap<String, DecodingKey>>>,
    /// When the keys were last fetched successfully; also serialises the refetch.
    last_refresh: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for TokenValidator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenValidator").finish_non_exhaustive()
    }
}

enum Rejection {
    Invalid,
    Backend(ApiError),
}

impl TokenValidator {
    #[must_use]
    pub fn new(backend: BackendClient, refresh_interval: Duration) -> Self {
        Self {
            backend,
            refresh_interval,
            keys: RwLock::new(Arc::new(HashMap::new())),
            last_refresh: Mutex::new(None),
        }
    }

    /// Verifies signature, expiry (`exp` is required) and not-before, and builds the principal.
    ///
    /// # Errors
    /// 401 "Invalid or expired token" for any invalid token; 503 when the keys are needed and
    /// the backend is unavailable.
    pub async fn authenticate(&self, token: &str) -> Result<Principal, ApiError> {
        match self.verify(token).await {
            Ok(principal) => Ok(principal),
            Err(Rejection::Invalid) => Err(ApiError::new(StatusCode::UNAUTHORIZED, INVALID_TOKEN)),
            Err(Rejection::Backend(error)) => Err(error),
        }
    }

    async fn verify(&self, token: &str) -> Result<Principal, Rejection> {
        let header = jsonwebtoken::decode_header(token).map_err(|_| Rejection::Invalid)?;
        if header.alg != Algorithm::RS256 {
            return Err(Rejection::Invalid);
        }
        let kid = header
            .kid
            .filter(|kid| !kid.trim().is_empty())
            .ok_or(Rejection::Invalid)?;
        let key = self.key(&kid).await?.ok_or(Rejection::Invalid)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.validate_nbf = true;
        validation.validate_aud = false;
        // Both backends (Java and Rust) always issue `exp`; a token without one would never
        // expire, so it is refused (jjwt in the Java service accepted it).
        validation.required_spec_claims = std::iter::once("exp".to_owned()).collect();
        validation.validate_exp = true;
        let claims = jsonwebtoken::decode::<Value>(token, &key, &validation)
            .map_err(|_| Rejection::Invalid)?
            .claims;
        let username = claims
            .get("sub")
            .and_then(Value::as_str)
            .filter(|sub| !sub.trim().is_empty())
            .ok_or(Rejection::Invalid)?
            .to_owned();
        let roles = roles(claims.get("auth"));
        if roles.is_empty() {
            return Err(Rejection::Invalid);
        }
        Ok(Principal { username, roles })
    }

    async fn key(&self, kid: &str) -> Result<Option<DecodingKey>, Rejection> {
        if let Some(key) = self.cached(kid) {
            return Ok(Some(key));
        }
        let mut last_refresh = self.last_refresh.lock().await;
        // Another request may have refetched while this one waited.
        if let Some(key) = self.cached(kid) {
            return Ok(Some(key));
        }
        let now = Instant::now();
        if last_refresh.is_some_and(|at| now < at + self.refresh_interval) {
            return Ok(None);
        }
        // Only an answered fetch starts the interval: after a failed one (503 to this caller)
        // the next request tries again, instead of rejecting valid tokens as 401 until the
        // interval ends. The lock keeps it to one fetch at a time.
        let jwks = self
            .backend
            .jwks()
            .await
            .map_err(|error| Rejection::Backend(error.into()))?;
        *last_refresh = Some(now);
        let mut fresh = HashMap::new();
        for jwk in jwks {
            let Some(id) = jwk.kid.clone() else { continue };
            if jwk.kty.as_deref() != Some("RSA")
                || jwk.alg.as_deref().is_some_and(|alg| alg != "RS256")
            {
                continue;
            }
            let (Some(n), Some(e)) = (&jwk.n, &jwk.e) else {
                tracing::warn!("Backend published an invalid RSA key {id}");
                return Err(Rejection::Invalid);
            };
            let key = DecodingKey::from_rsa_components(n, e).map_err(|_| {
                tracing::warn!("Backend published an invalid RSA key {id}");
                Rejection::Invalid
            })?;
            fresh.insert(id, key);
        }
        tracing::info!(
            "Loaded {} access-token verification key(s) from the backend",
            fresh.len()
        );
        *self.keys.write().expect("key cache lock") = Arc::new(fresh);
        Ok(self.cached(kid))
    }

    fn cached(&self, kid: &str) -> Option<DecodingKey> {
        self.keys.read().expect("key cache lock").get(kid).cloned()
    }
}

/// Role names (`ROLE_...`) of the `auth` claim; entries that are not roles are ignored.
#[must_use]
pub fn roles(auth: Option<&Value>) -> Vec<String> {
    let mut roles: Vec<String> = Vec::new();
    if let Some(Value::Array(entries)) = auth {
        for entry in entries {
            let role = match entry {
                Value::Object(map) => map.get("authority"),
                other => Some(other),
            };
            if let Some(Value::String(name)) = role
                && name.starts_with("ROLE_")
                && !roles.contains(name)
            {
                roles.push(name.clone());
            }
        }
    }
    roles
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_string_roles_are_accepted_and_non_roles_ignored() {
        let auth = json!([{"authority": "ROLE_CLIENT"}, "ROLE_ADMIN", "NOT_A_ROLE", {"authority": 5}, "ROLE_CLIENT"]);
        assert_eq!(roles(Some(&auth)), vec!["ROLE_CLIENT", "ROLE_ADMIN"]);
        assert_eq!(roles(Some(&json!("ROLE_ADMIN"))), Vec::<String>::new());
        assert_eq!(roles(None), Vec::<String>::new());
    }

    #[test]
    fn the_bearer_token_is_extracted_from_the_header() {
        assert_eq!(extract_token(Some("Bearer abc")), Some("abc"));
        assert_eq!(extract_token(Some("Bearer ")), Some(""));
        assert_eq!(extract_token(Some("bearer abc")), None);
        assert_eq!(extract_token(Some("Basic abc")), None);
        assert_eq!(extract_token(None), None);
    }

    #[test]
    fn admins_are_recognised_by_role() {
        let admin = Principal {
            username: "a".into(),
            roles: vec![ROLE_ADMIN.into()],
        };
        let client = Principal {
            username: "c".into(),
            roles: vec![ROLE_CLIENT.into()],
        };
        assert!(admin.is_admin() && !client.is_admin());
        assert!(client.has_any_role(&[ROLE_CLIENT, ROLE_ADMIN]));
    }

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    /// A validator whose backend is a closed local port: any key fetch fails at once.
    fn offline_validator() -> TokenValidator {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let backend = BackendClient::new(
            &format!("http://{address}"),
            "t",
            Duration::from_secs(1),
            Duration::from_secs(1),
            crate::telemetry::Telemetry::disabled(),
            std::sync::Arc::new(crate::metrics::Metrics::new()),
        );
        TokenValidator::new(backend, Duration::from_secs(3600))
    }

    fn token(header: &Value) -> String {
        let part = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
        format!(
            "{}.{}.{}",
            part(header),
            part(&json!({"sub": "client", "auth": ["ROLE_CLIENT"], "exp": 4_000_000_000_u64})),
            URL_SAFE_NO_PAD.encode(b"signature")
        )
    }

    fn unauthorized() -> ApiError {
        ApiError::new(StatusCode::UNAUTHORIZED, INVALID_TOKEN)
    }

    #[tokio::test]
    async fn tokens_that_are_not_rs256_with_a_kid_are_refused_without_a_key_fetch() {
        let validator = offline_validator();
        for bad in [
            String::new(),
            "not-a-jwt".to_owned(),
            "a.b.c".to_owned(),
            token(&json!({"alg": "HS256", "kid": "k1"})),
            token(&json!({"alg": "none", "kid": "k1"})),
            token(&json!({"alg": "RS512", "kid": "k1"})),
            token(&json!({"alg": "RS256"})),
            token(&json!({"alg": "RS256", "kid": "  "})),
        ] {
            assert_eq!(
                validator.authenticate(&bad).await.unwrap_err(),
                unauthorized(),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_kid_with_the_backend_down_is_503_on_every_attempt() {
        let validator = offline_validator();
        let rs256 = token(&json!({"alg": "RS256", "kid": "k1"}));
        for _ in 0..2 {
            // A failed fetch does not start the refresh interval, so the next request retries.
            assert_eq!(
                validator.authenticate(&rs256).await.unwrap_err(),
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Backend unavailable")
            );
        }
    }

    #[test]
    fn roles_ignore_non_strings_and_non_arrays() {
        assert_eq!(roles(Some(&json!([]))), Vec::<String>::new());
        assert_eq!(
            roles(Some(&json!({"authority": "ROLE_ADMIN"}))),
            Vec::<String>::new()
        );
        assert_eq!(
            roles(Some(&json!([null, 1, true, ["ROLE_ADMIN"]]))),
            Vec::<String>::new()
        );
        assert_eq!(
            roles(Some(&json!([{"role": "ROLE_ADMIN"}]))),
            Vec::<String>::new()
        );
        assert_eq!(
            roles(Some(&json!(["role_admin", "ROLE"]))),
            Vec::<String>::new()
        );
        assert_eq!(roles(Some(&json!(["ROLE_"]))), vec!["ROLE_"]);
    }

    #[test]
    fn a_principal_without_roles_matches_nothing() {
        let nobody = Principal {
            username: "n".into(),
            roles: Vec::new(),
        };
        assert!(!nobody.is_admin());
        assert!(!nobody.has_any_role(&[ROLE_CLIENT, ROLE_ADMIN]));
        let client = Principal {
            username: "c".into(),
            roles: vec![ROLE_CLIENT.into()],
        };
        assert!(!client.has_any_role(&[ROLE_ADMIN]));
        assert!(!client.has_any_role(&[]));
    }

    #[test]
    fn only_the_exact_bearer_prefix_is_stripped() {
        assert_eq!(extract_token(Some("Bearer  abc")), Some(" abc"));
        assert_eq!(extract_token(Some("Bearer")), None);
        assert_eq!(extract_token(Some(" Bearer abc")), None);
        assert_eq!(extract_token(Some("")), None);
    }
}
