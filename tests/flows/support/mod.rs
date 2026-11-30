//! Flow-test support: a disposable PostgreSQL container (the production image, one per test
//! binary, removed when the process exits; `TEST_DATABASE_URL` points at an existing server
//! instead), a fresh database per test, the [`FakeBackend`], RS256 access tokens and a
//! [`MutableClock`]. The scheduled jobs are not started; tests drive settlement, outbox retries
//! and the feed poller explicitly, as the Java flow tests do.

pub mod backend;

use std::collections::HashMap;
use std::io::Write as _;
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeDelta, Utc};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use payment_service_rs::app::App;
use payment_service_rs::clock::{Clock, MutableClock};
use payment_service_rs::config::Config;
use payment_service_rs::events::EventProcessor;
use payment_service_rs::settlement::SettlementJob;
use payment_service_rs::telemetry::Telemetry;
use payment_service_rs::{db, http, migrate};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use tower::ServiceExt;

pub use backend::{FakeBackend, Order, SERVICE_TOKEN, WEBHOOK_SECRET};

const KEY: &str = include_str!("test-key.pem");
const OTHER_KEY: &str = include_str!("other-key.pem");
const MODULUS: &str = include_str!("test-key.n");
pub const KID: &str = "test-key";
pub const VISA: &str = "4242 4242 4242 4242";
pub const MASTERCARD: &str = "5555 5555 5555 4444";
pub const DECLINED: &str = "4000 0000 0000 0002";
pub const INSUFFICIENT: &str = "4000 0000 0000 9995";
pub const THREE_DS: &str = "4000 0000 0000 3220";
pub const SETTLES: &str = "4000 0000 0000 0077";
pub const TIMES_OUT: &str = "4000 0000 0000 0119";
pub const TWICE: &str = "4000 0000 0000 0259";

struct Database {
    host: String,
    port: u16,
    user: String,
    password: String,
}

static DATABASE: OnceLock<Database> = OnceLock::new();
static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The production PostgreSQL image (awesome-localstack's Compose pin).
const POSTGRES_IMAGE: &str = "postgres:16.14-bookworm@sha256:92620daddcd947f8d5ab5ba66e848702fe443d87fed30c4cea8e389fd78dfc55";

/// `TEST_DATABASE_URL` (`postgres://user:password@host:port`), or a PostgreSQL container that a
/// watcher process removes as soon as this test process exits. Without Docker the tests fail
/// when `CI` is set and are skipped, loudly, otherwise.
fn database() -> &'static Database {
    DATABASE.get_or_init(|| {
        if let Ok(url) = std::env::var("TEST_DATABASE_URL") {
            return parse_url(&url);
        }
        if !docker_available() {
            skip_without_docker();
        }
        start_container()
    })
}

fn parse_url(url: &str) -> Database {
    let rest = url
        .trim_start_matches("postgres://")
        .trim_start_matches("postgresql://");
    let (credentials, location) = rest.split_once('@').expect("user:password@host:port");
    let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let location = location.split('/').next().unwrap();
    let (host, port) = location.split_once(':').unwrap_or((location, "5432"));
    Database {
        host: host.into(),
        port: port.parse().unwrap(),
        user: user.into(),
        password: password.into(),
    }
}

fn docker_available() -> bool {
    Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Every flow test needs the database, so without Docker the whole test binary stops here with
/// success: libtest prints no `test result` line for it, and stderr says why.
fn skip_without_docker() -> ! {
    assert!(
        std::env::var_os("CI").is_none(),
        "Docker is required for the flow tests in CI (or set TEST_DATABASE_URL)"
    );
    // Straight to stderr: libtest captures `eprintln!` inside a test.
    let _ = writeln!(
        std::io::stderr(),
        "\nSKIPPED: the flow tests need Docker (to start {POSTGRES_IMAGE}) or TEST_DATABASE_URL; \
         none of them ran\n"
    );
    std::process::exit(0);
}

fn start_container() -> Database {
    let name = format!("payment-service-rs-test-postgres-{}", std::process::id());
    let started = Command::new("docker")
        .args(["run", "-d", "--rm", "--name", &name])
        .args(["-e", "POSTGRES_PASSWORD=test", "-p", "127.0.0.1::5432"])
        .arg(POSTGRES_IMAGE)
        .args(["-c", "max_connections=400", "-c", "fsync=off"])
        .output()
        .expect("docker run");
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    // Removes the container once this process is gone, however the tests end.
    Command::new("sh")
        .arg("-c")
        .arg(format!(
            "while kill -0 {} 2>/dev/null; do sleep 1; done; docker rm -f {name} >/dev/null 2>&1",
            std::process::id()
        ))
        .spawn()
        .expect("watcher");
    let port = Command::new("docker")
        .args(["port", &name, "5432/tcp"])
        .output()
        .expect("docker port");
    let mapping = String::from_utf8(port.stdout).unwrap();
    let port: u16 = mapping
        .lines()
        .next()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    Database {
        host: "127.0.0.1".into(),
        port,
        user: "postgres".into(),
        password: "test".into(),
    }
}

async fn admin_connection() -> PgConnection {
    let db = database();
    let options = sqlx::postgres::PgConnectOptions::new()
        .host(&db.host)
        .port(db.port)
        .username(&db.user)
        .password(&db.password)
        .database("postgres");
    for _ in 0..120 {
        if let Ok(connection) = PgConnection::connect_with(&options).await {
            return connection;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("PostgreSQL did not start");
}

/// A new, empty database; returns the environment that points the service at it.
pub async fn fresh_database() -> HashMap<String, String> {
    let name = format!(
        "t{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let mut admin = admin_connection().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut admin)
        .await
        .unwrap();
    let db = database();
    HashMap::from([
        (
            "SPRING_DATASOURCE_URL".to_owned(),
            format!(
                "jdbc:postgresql://{}:{}/{name}?currentSchema=payment",
                db.host, db.port
            ),
        ),
        ("SPRING_DATASOURCE_USERNAME".to_owned(), db.user.clone()),
        ("SPRING_DATASOURCE_PASSWORD".to_owned(), db.password.clone()),
    ])
}

pub fn jwks() -> Value {
    json!({"keys": [{"kty": "RSA", "use": "sig", "alg": "RS256", "kid": KID, "n": MODULUS.trim(), "e": "AQAB"}]})
}

pub fn start() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-15T10:00:00Z")
        .unwrap()
        .to_utc()
}

pub struct TestApp {
    pub app: Arc<App>,
    pub backend: FakeBackend,
    pub clock: Arc<MutableClock>,
    pub pool: PgPool,
    pub config: Config,
}

pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
    pub text: String,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

impl TestApp {
    pub async fn new() -> Self {
        Self::with_env(&[]).await
    }

    /// A migrated database, the fake backend and the app; `overrides` are environment variables.
    pub async fn with_env(overrides: &[(&str, &str)]) -> Self {
        let backend = FakeBackend::start(jwks()).await;
        let mut env = fresh_database().await;
        env.insert("BACKEND_BASE_URL".into(), backend.url.clone());
        env.insert("PAYMENT_SERVICE_TOKEN".into(), SERVICE_TOKEN.into());
        env.insert("PAYMENT_WEBHOOK_SECRET".into(), WEBHOOK_SECRET.into());
        for (key, value) in overrides {
            env.insert((*key).into(), (*value).into());
        }
        let config = Config::from_map(&env).unwrap();
        let pool = db::pool(&config.db);
        {
            let mut connection = pool.acquire().await.unwrap();
            migrate::run(&mut connection, &config.db.schema)
                .await
                .unwrap();
        }
        let clock = Arc::new(MutableClock::new(start()));
        let app = App::new(&config, pool.clone(), clock.clone(), Telemetry::disabled());
        Self {
            app,
            backend,
            clock,
            pool,
            config,
        }
    }

    pub fn advance(&self, by: TimeDelta) {
        self.clock.advance(by);
    }

    pub async fn send(&self, request: Request<Body>) -> Response {
        let response = http::router(self.app.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Response {
            status,
            headers,
            body,
            text,
        }
    }

    /// `method path` with an optional bearer token and JSON body; `extra` are more headers.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
        extra: &[(&str, &str)],
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        self.send(request.body(body).unwrap()).await
    }

    pub async fn get(&self, path: &str, token: &str) -> Response {
        self.call("GET", path, Some(token), None, &[]).await
    }

    /// Pays `order_id` with `card` under `key`, and waits for the after-commit delivery.
    pub async fn pay(&self, token: &str, order_id: i64, card: &str, key: &str) -> Response {
        self.pay_with(token, order_id, card, key, &[]).await
    }

    pub async fn pay_with(
        &self,
        token: &str,
        order_id: i64,
        card: &str,
        key: &str,
        extra: &[(&str, &str)],
    ) -> Response {
        let mut headers = vec![("idempotency-key", key)];
        headers.extend_from_slice(extra);
        let response = self
            .call(
                "POST",
                "/api/v1/payments",
                Some(token),
                Some(&card_body(order_id, card)),
                &headers,
            )
            .await;
        self.delivered().await;
        response
    }

    pub async fn three_ds(&self, token: &str, payment_id: &str, code: &str) -> Response {
        let response = self
            .call(
                "POST",
                &format!("/api/v1/payments/{payment_id}/3ds"),
                Some(token),
                Some(&json!({"code": code})),
                &[],
            )
            .await;
        self.delivered().await;
        response
    }

    /// Waits until every after-commit delivery triggered so far has run.
    pub async fn delivered(&self) {
        assert!(
            self.app
                .dispatcher
                .await_triggered(Duration::from_secs(10))
                .await
        );
    }

    pub async fn settle(&self) -> usize {
        let settled = SettlementJob::new(self.app.clone())
            .settle_due()
            .await
            .unwrap();
        self.delivered().await;
        settled
    }

    pub async fn retry(&self) -> usize {
        self.app.dispatcher.dispatch_due().await.unwrap()
    }

    pub fn processor(&self) -> EventProcessor {
        EventProcessor::new(self.app.clone())
    }

    pub async fn poll(&self) -> usize {
        self.processor().poll().await
    }

    pub async fn scalar_i64(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }
}

pub fn card_body(order_id: i64, number: &str) -> Value {
    json!({"orderId": order_id, "card": {"number": number, "expiryMonth": 12, "expiryYear": 2030, "cvc": "123", "holderName": "Jan Kowalski"}})
}

/// An RS256 access token as the backend issues it (`sub`, `auth` roles, `exp`).
pub fn token(username: &str, roles: &[&str]) -> String {
    let auth: Vec<Value> = roles.iter().map(|r| json!({"authority": r})).collect();
    sign(
        KEY,
        KID,
        &json!({"sub": username, "auth": auth, "iat": Utc::now().timestamp(), "exp": Utc::now().timestamp() + 3600}),
    )
}

pub fn client(username: &str) -> String {
    token(username, &["ROLE_CLIENT"])
}

pub fn admin() -> String {
    token("admin", &["ROLE_ADMIN"])
}

pub fn sign(pem: &str, kid: &str, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.into());
    jsonwebtoken::encode(
        &header,
        claims,
        &EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
    )
    .unwrap()
}

pub fn sign_with_other_key(kid: &str, claims: &Value) -> String {
    sign(OTHER_KEY, kid, claims)
}

/// An HS256 token signed with the public modulus as the secret (key confusion).
pub fn hmac_token() -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let header = URL_SAFE_NO_PAD.encode(json!({"alg": "HS256", "kid": KID}).to_string());
    let payload = URL_SAFE_NO_PAD.encode(json!({"sub": "admin", "auth": [{"authority": "ROLE_ADMIN"}], "exp": Utc::now().timestamp() + 600}).to_string());
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(MODULUS.trim().as_bytes()).unwrap();
    mac.update(format!("{header}.{payload}").as_bytes());
    format!(
        "{header}.{payload}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

pub fn unsigned_token() -> String {
    let header = URL_SAFE_NO_PAD.encode(json!({"alg": "none", "kid": KID}).to_string());
    let payload = URL_SAFE_NO_PAD
        .encode(json!({"sub": "admin", "auth": [{"authority": "ROLE_ADMIN"}]}).to_string());
    format!("{header}.{payload}.")
}

/// The local date-time the app's clock shows, as the API formats it.
pub fn local_now(clock: &MutableClock) -> String {
    payment_service_rs::clock::format_local(&clock.now())
}
