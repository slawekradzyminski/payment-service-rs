//! Runtime configuration from the environment. Variable names (`SPRING_PROFILES_ACTIVE`,
//! `SPRING_DATASOURCE_*`, `SPRING_ARTEMIS_*`), the JDBC-style datasource URL and the duration
//! formats are kept for compatibility with existing deployments. The `docker` profile requires
//! the secrets; without it, local defaults apply.

use std::collections::HashMap;
use std::time::Duration;

use thiserror::Error;

/// How the service receives the backend's commerce events (`EVENTS_TRANSPORT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Feed,
    Broker,
}

/// `Debug` of the config structs prints `***` for every secret (passwords, service token,
/// webhook secret), so a logged or panicking config never leaks them.
const REDACTED: &str = "***";

#[derive(Clone)]
pub struct DbConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    /// `currentSchema` of the JDBC URL; the migrations create and use it.
    pub schema: String,
    pub username: String,
    pub password: String,
    pub max_connections: u32,
    pub min_connections: u32,
}

impl std::fmt::Debug for DbConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("schema", &self.schema)
            .field("username", &self.username)
            .field("password", &REDACTED)
            .field("max_connections", &self.max_connections)
            .field("min_connections", &self.min_connections)
            .finish()
    }
}

#[derive(Clone)]
pub struct BrokerConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// Multicast address; this service reads `<address>::<address>.payment-service`.
    pub address: String,
    pub concurrency: usize,
}

impl std::fmt::Debug for BrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &REDACTED)
            .field("address", &self.address)
            .field("concurrency", &self.concurrency)
            .finish()
    }
}

#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per independent runtime switch"
)]
pub struct Config {
    pub port: u16,
    pub db: DbConfig,
    pub backend_base_url: String,
    pub backend_connect_timeout: Duration,
    pub backend_read_timeout: Duration,
    pub service_token: String,
    pub webhook_secret: String,
    pub settlement_delay: Duration,
    pub three_ds_timeout: Duration,
    pub settlement_enabled: bool,
    pub settlement_interval: Duration,
    pub notifications_retry_enabled: bool,
    pub notifications_retry_interval: Duration,
    pub events_enabled: bool,
    pub transport: Transport,
    pub poll_interval: Duration,
    pub broker: BrokerConfig,
    pub jwks_refresh_interval: Duration,
    pub expose_health: bool,
    pub expose_prometheus: bool,
    pub ecs_logs: bool,
    pub tracing_enabled: bool,
    pub otlp_endpoint: String,
    pub sampling_probability: f64,
    /// `APP_BUG_MODE`: planted training defects ([`crate::bugs`]); refused in production.
    pub bug_mode: bool,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("port", &self.port)
            .field("db", &self.db)
            .field("backend_base_url", &self.backend_base_url)
            .field("backend_connect_timeout", &self.backend_connect_timeout)
            .field("backend_read_timeout", &self.backend_read_timeout)
            .field("service_token", &REDACTED)
            .field("webhook_secret", &REDACTED)
            .field("settlement_delay", &self.settlement_delay)
            .field("three_ds_timeout", &self.three_ds_timeout)
            .field("settlement_enabled", &self.settlement_enabled)
            .field("settlement_interval", &self.settlement_interval)
            .field(
                "notifications_retry_enabled",
                &self.notifications_retry_enabled,
            )
            .field(
                "notifications_retry_interval",
                &self.notifications_retry_interval,
            )
            .field("events_enabled", &self.events_enabled)
            .field("transport", &self.transport)
            .field("poll_interval", &self.poll_interval)
            .field("broker", &self.broker)
            .field("jwks_refresh_interval", &self.jwks_refresh_interval)
            .field("expose_health", &self.expose_health)
            .field("expose_prometheus", &self.expose_prometheus)
            .field("ecs_logs", &self.ecs_logs)
            .field("tracing_enabled", &self.tracing_enabled)
            .field("otlp_endpoint", &self.otlp_endpoint)
            .field("sampling_probability", &self.sampling_probability)
            .field("bug_mode", &self.bug_mode)
            .finish()
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("{0} must be set")]
    Missing(&'static str),
    #[error("{name} has an invalid value '{value}': {reason}")]
    Invalid {
        name: &'static str,
        value: String,
        reason: String,
    },
    #[error("APP_BUG_MODE must be off in production: it plants defects for training")]
    BugModeInProduction,
}

impl Config {
    /// Reads the process environment.
    ///
    /// # Errors
    /// A required variable is missing or a value cannot be parsed.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_map(&std::env::vars().collect())
    }

    /// Reads configuration from `env` (the process environment in production, a map in tests).
    ///
    /// # Errors
    /// A required variable is missing or a value cannot be parsed.
    #[expect(clippy::too_many_lines, reason = "a flat table of variables")]
    pub fn from_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let get = |name: &str| env.get(name).map(String::as_str);
        let profiles: Vec<&str> = get("SPRING_PROFILES_ACTIVE")
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .collect();
        let docker = profiles.contains(&"docker");

        let default_host = if docker { "postgres" } else { "localhost" };
        let jdbc_url = get("SPRING_DATASOURCE_URL").map_or_else(
            || format!("jdbc:postgresql://{default_host}:5432/testdb?currentSchema=payment"),
            ToOwned::to_owned,
        );
        let jdbc = parse_jdbc_url(&jdbc_url).map_err(|reason| ConfigError::Invalid {
            name: "SPRING_DATASOURCE_URL",
            value: jdbc_url.clone(),
            reason,
        })?;
        let db = DbConfig {
            host: jdbc.host,
            port: jdbc.port,
            database: jdbc.database,
            schema: jdbc.schema.unwrap_or_else(|| "payment".to_owned()),
            username: get("SPRING_DATASOURCE_USERNAME")
                .unwrap_or("postgres")
                .to_owned(),
            password: get("SPRING_DATASOURCE_PASSWORD")
                .unwrap_or("postgres")
                .to_owned(),
            max_connections: 3,
            min_connections: 1,
        };

        // The docker profile has no defaults for the secrets: the service refuses to start.
        let secret = |name: &'static str, local: &str| -> Result<String, ConfigError> {
            match get(name) {
                Some(value) => Ok(value.to_owned()),
                None if docker => Err(ConfigError::Missing(name)),
                None => Ok(local.to_owned()),
            }
        };
        let service_token = secret("PAYMENT_SERVICE_TOKEN", "local-payment-token")?;
        let webhook_secret = secret("PAYMENT_WEBHOOK_SECRET", "local-payment-webhook-secret")?;
        if webhook_secret.trim().is_empty() {
            return Err(ConfigError::Invalid {
                name: "PAYMENT_WEBHOOK_SECRET",
                value: String::new(),
                reason: "payment.webhook-secret (PAYMENT_WEBHOOK_SECRET) must be configured"
                    .to_owned(),
            });
        }

        let duration = |name: &'static str, default: Duration| -> Result<Duration, ConfigError> {
            get(name).map_or(Ok(default), |value| {
                parse_duration(value).ok_or_else(|| ConfigError::Invalid {
                    name,
                    value: value.to_owned(),
                    reason: "expected an ISO-8601 duration such as PT10S or a value such as 10s"
                        .to_owned(),
                })
            })
        };
        let flag = |name: &'static str, default: bool| -> Result<bool, ConfigError> {
            get(name).map_or(Ok(default), |value| {
                parse_bool(value).ok_or_else(|| ConfigError::Invalid {
                    name,
                    value: value.to_owned(),
                    reason: "expected true or false".to_owned(),
                })
            })
        };

        let transport = match get("EVENTS_TRANSPORT")
            .unwrap_or("feed")
            .trim()
            .to_lowercase()
            .as_str()
        {
            "feed" => Transport::Feed,
            "broker" => Transport::Broker,
            other => {
                return Err(ConfigError::Invalid {
                    name: "EVENTS_TRANSPORT",
                    value: other.to_owned(),
                    reason: "payment.events.transport must be 'feed' or 'broker'".to_owned(),
                });
            }
        };

        let broker_url = get("SPRING_ARTEMIS_BROKER_URL").unwrap_or("tcp://activemq:61616");
        let (broker_host, broker_port) =
            parse_broker_url(broker_url).ok_or_else(|| ConfigError::Invalid {
                name: "SPRING_ARTEMIS_BROKER_URL",
                value: broker_url.to_owned(),
                reason: "expected tcp://host:port".to_owned(),
            })?;
        let concurrency = number(
            get("EVENTS_BROKER_CONCURRENCY"),
            "EVENTS_BROKER_CONCURRENCY",
            1,
        )?;

        let exposure =
            get("MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE").unwrap_or("health,prometheus");
        let endpoints: Vec<&str> = exposure.split(',').map(str::trim).collect();
        let exposes = |endpoint: &str| endpoints.contains(&"*") || endpoints.contains(&endpoint);

        let probability = get("TRACING_SAMPLING_PROBABILITY").unwrap_or("1.0");
        let sampling_probability: f64 =
            probability
                .trim()
                .parse()
                .map_err(|_| ConfigError::Invalid {
                    name: "TRACING_SAMPLING_PROBABILITY",
                    value: probability.to_owned(),
                    reason: "expected a number between 0 and 1".to_owned(),
                })?;

        // An empty APP_BUG_MODE means the default (off).
        let bug_mode = match get("APP_BUG_MODE") {
            Some(value) if value.trim().is_empty() => false,
            _ => flag("APP_BUG_MODE", false)?,
        };
        let production = get("APP_DEPLOYMENT")
            .is_some_and(|deployment| deployment.trim().eq_ignore_ascii_case("production"));
        if bug_mode && production {
            return Err(ConfigError::BugModeInProduction);
        }

        Ok(Self {
            port: number(get("SERVER_PORT"), "SERVER_PORT", 4004)?,
            db,
            backend_base_url: get("BACKEND_BASE_URL")
                .unwrap_or(if docker {
                    "http://backend:4001"
                } else {
                    "http://localhost:4001"
                })
                .trim_end_matches('/')
                .to_owned(),
            backend_connect_timeout: Duration::from_secs(2),
            backend_read_timeout: Duration::from_secs(10),
            service_token,
            webhook_secret,
            settlement_delay: duration("PAYMENT_SETTLEMENT_DELAY", Duration::from_secs(10))?,
            three_ds_timeout: duration("PAYMENT_THREE_DS_TIMEOUT", Duration::from_mins(15))?,
            settlement_enabled: flag("PAYMENT_SETTLEMENT_ENABLED", true)?,
            settlement_interval: duration("PAYMENT_SETTLEMENT_INTERVAL", Duration::from_secs(2))?,
            notifications_retry_enabled: flag("PAYMENT_NOTIFICATIONS_RETRY_ENABLED", true)?,
            notifications_retry_interval: duration(
                "PAYMENT_NOTIFICATIONS_RETRY_INTERVAL",
                Duration::from_secs(30),
            )?,
            events_enabled: flag("PAYMENT_EVENTS_ENABLED", true)?,
            transport,
            poll_interval: duration("PAYMENT_EVENTS_POLL_INTERVAL", Duration::from_secs(5))?,
            broker: BrokerConfig {
                host: broker_host,
                port: broker_port,
                user: get("SPRING_ARTEMIS_USER").unwrap_or("admin").to_owned(),
                password: get("SPRING_ARTEMIS_PASSWORD").unwrap_or("admin").to_owned(),
                address: get("EVENTS_BROKER_ADDRESS")
                    .unwrap_or("awesome.commerce.events")
                    .to_owned(),
                concurrency,
            },
            jwks_refresh_interval: duration("JWT_JWKS_REFRESH_INTERVAL", Duration::from_secs(10))?,
            expose_health: exposes("health"),
            expose_prometheus: exposes("prometheus"),
            ecs_logs: get("LOGGING_STRUCTURED_FORMAT_CONSOLE")
                .is_some_and(|format| format.trim().eq_ignore_ascii_case("ecs")),
            tracing_enabled: flag("TRACING_ENABLED", false)?,
            otlp_endpoint: get("TRACING_OTLP_ENDPOINT")
                .unwrap_or("http://jaeger:4318/v1/traces")
                .to_owned(),
            sampling_probability,
            bug_mode,
        })
    }
}

fn number<T: std::str::FromStr>(
    value: Option<&str>,
    name: &'static str,
    default: T,
) -> Result<T, ConfigError> {
    value.map_or(Ok(default), |text| {
        text.trim().parse().map_err(|_| ConfigError::Invalid {
            name,
            value: text.to_owned(),
            reason: "expected a positive integer".to_owned(),
        })
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct JdbcUrl {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub schema: Option<String>,
}

/// `jdbc:postgresql://host[:port]/database[?currentSchema=...&...]`, as the Compose files pass it.
///
/// # Errors
/// The URL is not a PostgreSQL JDBC URL.
pub fn parse_jdbc_url(url: &str) -> Result<JdbcUrl, String> {
    let rest = url
        .strip_prefix("jdbc:postgresql://")
        .ok_or("expected jdbc:postgresql://host:port/database")?;
    let (location, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = location.split_once('/').unwrap_or((location, ""));
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (
            host,
            port.parse::<u16>()
                .map_err(|_| format!("invalid port '{port}'"))?,
        ),
        None => (authority, 5432),
    };
    if host.is_empty() {
        return Err("missing host".to_owned());
    }
    let schema = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "currentSchema")
        .map(|(_, value)| value.split(',').next().unwrap_or(value).to_owned())
        .filter(|value| !value.is_empty());
    Ok(JdbcUrl {
        host: host.to_owned(),
        port,
        database: if database.is_empty() {
            "postgres".to_owned()
        } else {
            database.to_owned()
        },
        schema,
    })
}

/// Host and port of an Artemis URL (`tcp://host:port[?params]`). The AMQP acceptor shares the port.
#[must_use]
pub fn parse_broker_url(url: &str) -> Option<(String, u16)> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.split(['?', '/', ',']).next()?;
    let rest = rest.trim_start_matches('(');
    let (host, port) = rest.rsplit_once(':')?;
    Some((host.to_owned(), port.parse().ok()?))
}

/// Duration formats: ISO-8601 (`PT10S`, `PT1M30S`, `P1D`) or a number with an
/// optional unit (`500ms`, `10s`, `2m`, `1h`, `1d`; no unit means milliseconds).
#[must_use]
pub fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let upper = text.to_ascii_uppercase();
    if upper.starts_with('P') || upper.starts_with("-P") || upper.starts_with("+P") {
        return parse_iso_duration(upper.trim_start_matches('+'));
    }
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (amount, unit) = text.split_at(split);
    let amount: u64 = amount.parse().ok()?;
    let millis = match unit.to_ascii_lowercase().as_str() {
        "" | "ms" => amount,
        "ns" => return Some(Duration::from_nanos(amount)),
        "us" => return Some(Duration::from_micros(amount)),
        "s" => amount.checked_mul(1000)?,
        "m" => amount.checked_mul(60_000)?,
        "h" => amount.checked_mul(3_600_000)?,
        "d" => amount.checked_mul(86_400_000)?,
        _ => return None,
    };
    Some(Duration::from_millis(millis))
}

fn parse_iso_duration(text: &str) -> Option<Duration> {
    if text.starts_with('-') {
        return None;
    }
    let body = text.strip_prefix('P').filter(|body| !body.is_empty())?;
    let (days, time) = match body.split_once('T') {
        Some((days, time)) => (days, Some(time)),
        None => (body, None),
    };
    let mut seconds = 0f64;
    if !days.is_empty() {
        let value = days.strip_suffix('D')?;
        seconds += value.parse::<f64>().ok()? * 86_400.0;
    }
    if let Some(mut time) = time {
        if time.is_empty() {
            return None;
        }
        for (suffix, factor) in [('H', 3600.0), ('M', 60.0), ('S', 1.0)] {
            if let Some(index) = time.find(suffix) {
                let value: f64 = time[..index].parse().ok()?;
                seconds += value * factor;
                time = &time[index + 1..];
            }
        }
        if !time.is_empty() {
            return None;
        }
    }
    // try_from also refuses what Duration cannot hold (from_secs_f64 would panic).
    if seconds < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds).ok()
}

fn parse_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Some(true),
        "false" | "off" | "no" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn debug_output_redacts_every_secret() {
        let config = Config::from_map(&env(&[
            ("SPRING_DATASOURCE_PASSWORD", "db-secret-1"),
            ("SPRING_ARTEMIS_PASSWORD", "broker-secret-2"),
            ("PAYMENT_SERVICE_TOKEN", "service-secret-3"),
            ("PAYMENT_WEBHOOK_SECRET", "webhook-secret-4"),
        ]))
        .unwrap();
        let debug = format!("{config:?}");
        for secret in [
            "db-secret-1",
            "broker-secret-2",
            "service-secret-3",
            "webhook-secret-4",
        ] {
            assert!(!debug.contains(secret), "{secret} leaked: {debug}");
        }
        assert!(debug.contains("password: \"***\""), "{debug}");
        assert!(debug.contains("webhook_secret: \"***\""), "{debug}");
        assert!(debug.contains("backend_base_url"), "{debug}");
    }

    #[test]
    fn jdbc_urls_of_the_compose_files_are_understood() {
        assert_eq!(
            parse_jdbc_url("jdbc:postgresql://postgres:5432/testdb?currentSchema=payment"),
            Ok(JdbcUrl {
                host: "postgres".into(),
                port: 5432,
                database: "testdb".into(),
                schema: Some("payment".into())
            })
        );
        let url = parse_jdbc_url("jdbc:postgresql://db/payment").unwrap();
        assert_eq!((url.port, url.schema), (5432, None));
        assert!(parse_jdbc_url("postgres://x/y").is_err());
    }

    #[test]
    fn iso_durations_are_understood() {
        assert_eq!(parse_duration("PT10S"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration("PT15M"), Some(Duration::from_mins(15)));
        assert_eq!(parse_duration("PT0.5S"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("P1DT1H"), Some(Duration::from_hours(25)));
        assert_eq!(parse_duration("10s"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration("250"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("PT"), None);
        assert_eq!(parse_duration("ten"), None);
    }

    #[test]
    fn broker_urls_keep_host_and_port() {
        assert_eq!(
            parse_broker_url("tcp://activemq:61616"),
            Some(("activemq".into(), 61616))
        );
        assert_eq!(
            parse_broker_url("tcp://toxiproxy:16161?reconnectAttempts=-1"),
            Some(("toxiproxy".into(), 16161))
        );
    }

    #[test]
    fn defaults_match_application_yml() {
        let config = Config::from_map(&env(&[])).unwrap();
        assert_eq!(config.port, 4004);
        assert_eq!(config.db.host, "localhost");
        assert_eq!(config.db.schema, "payment");
        assert_eq!(config.backend_base_url, "http://localhost:4001");
        assert_eq!(config.service_token, "local-payment-token");
        assert_eq!(config.settlement_delay, Duration::from_secs(10));
        assert_eq!(config.transport, Transport::Feed);
        assert_eq!(config.broker.address, "awesome.commerce.events");
        assert!(config.expose_prometheus && !config.tracing_enabled && !config.ecs_logs);
    }

    #[test]
    fn the_docker_profile_requires_the_secrets() {
        let missing = Config::from_map(&env(&[("SPRING_PROFILES_ACTIVE", "docker,demo")]));
        assert_eq!(
            missing.unwrap_err(),
            ConfigError::Missing("PAYMENT_SERVICE_TOKEN")
        );
        let config = Config::from_map(&env(&[
            ("SPRING_PROFILES_ACTIVE", "docker"),
            ("PAYMENT_SERVICE_TOKEN", "t"),
            ("PAYMENT_WEBHOOK_SECRET", "s"),
            ("EVENTS_TRANSPORT", "Broker"),
        ]))
        .unwrap();
        assert_eq!(config.db.host, "postgres");
        assert_eq!(config.backend_base_url, "http://backend:4001");
        assert_eq!(config.transport, Transport::Broker);
    }

    #[test]
    fn a_blank_webhook_secret_or_unknown_transport_is_refused() {
        assert!(Config::from_map(&env(&[("PAYMENT_WEBHOOK_SECRET", " ")])).is_err());
        assert!(Config::from_map(&env(&[("EVENTS_TRANSPORT", "kafka")])).is_err());
    }

    fn invalid(pairs: &[(&str, &str)]) -> &'static str {
        match Config::from_map(&env(pairs)) {
            Err(ConfigError::Invalid { name, .. }) => name,
            other => panic!("expected an invalid value, got {other:?}"),
        }
    }

    #[test]
    fn simple_durations_take_every_unit() {
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("7ns"), Some(Duration::from_nanos(7)));
        assert_eq!(parse_duration("7us"), Some(Duration::from_micros(7)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_hours(1)));
        assert_eq!(parse_duration("1d"), Some(Duration::from_hours(24)));
        assert_eq!(parse_duration("10S"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration(" 3s "), Some(Duration::from_secs(3)));
        assert_eq!(parse_duration("0"), Some(Duration::ZERO));
        for bad in [
            "",
            "  ",
            "-10s",
            "10 s",
            "1.5s",
            "10w",
            "s",
            "18446744073709551615s",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn iso_durations_combine_their_parts() {
        assert_eq!(parse_duration("pt10s"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration("+PT10S"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration("PT1H30M"), Some(Duration::from_mins(90)));
        assert_eq!(
            parse_duration("PT1M30.5S"),
            Some(Duration::from_millis(90_500))
        );
        assert_eq!(parse_duration("P2D"), Some(Duration::from_hours(48)));
        assert_eq!(parse_duration("PT0S"), Some(Duration::ZERO));
        for bad in [
            "-PT1S", "PT-1S", "PT1S1S", "PT1S1M", "PTS", "P1H", "PT1X", "P1DT", "PTNaNS", "P",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_unrepresentable_iso_duration_is_refused_without_panicking() {
        assert_eq!(parse_duration("PTinfS"), None);
        assert_eq!(parse_duration("PT1e30S"), None);
        assert_eq!(parse_duration("P1e300D"), None);
    }

    #[test]
    fn booleans_take_every_accepted_spelling() {
        for (value, expected) in [
            ("true", true),
            (" ON ", true),
            ("yes", true),
            ("1", true),
            ("False", false),
            ("off", false),
            ("no", false),
            ("0", false),
        ] {
            let config = Config::from_map(&env(&[("TRACING_ENABLED", value)])).unwrap();
            assert_eq!(config.tracing_enabled, expected, "{value}");
        }
        assert_eq!(invalid(&[("TRACING_ENABLED", "maybe")]), "TRACING_ENABLED");
        assert_eq!(
            invalid(&[("PAYMENT_SETTLEMENT_ENABLED", "")]),
            "PAYMENT_SETTLEMENT_ENABLED"
        );
    }

    #[test]
    fn invalid_values_name_their_variable() {
        assert_eq!(invalid(&[("SERVER_PORT", "70000")]), "SERVER_PORT");
        assert_eq!(invalid(&[("SERVER_PORT", "-1")]), "SERVER_PORT");
        assert_eq!(
            invalid(&[("EVENTS_BROKER_CONCURRENCY", "two")]),
            "EVENTS_BROKER_CONCURRENCY"
        );
        assert_eq!(
            invalid(&[("PAYMENT_SETTLEMENT_DELAY", "soon")]),
            "PAYMENT_SETTLEMENT_DELAY"
        );
        assert_eq!(
            invalid(&[("TRACING_SAMPLING_PROBABILITY", "half")]),
            "TRACING_SAMPLING_PROBABILITY"
        );
        assert_eq!(
            invalid(&[("SPRING_ARTEMIS_BROKER_URL", "tcp://activemq")]),
            "SPRING_ARTEMIS_BROKER_URL"
        );
        assert_eq!(
            invalid(&[("SPRING_DATASOURCE_URL", "jdbc:postgresql://:5432/db")]),
            "SPRING_DATASOURCE_URL"
        );
    }

    #[test]
    fn an_invalid_value_error_quotes_the_value_and_reason() {
        let error = Config::from_map(&env(&[("EVENTS_TRANSPORT", " Kafka ")])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "EVENTS_TRANSPORT has an invalid value 'kafka': payment.events.transport must be 'feed' or 'broker'"
        );
        assert_eq!(
            ConfigError::Missing("PAYMENT_WEBHOOK_SECRET").to_string(),
            "PAYMENT_WEBHOOK_SECRET must be set"
        );
    }

    #[test]
    fn the_docker_profile_also_requires_the_webhook_secret() {
        let error = Config::from_map(&env(&[
            ("SPRING_PROFILES_ACTIVE", "demo, docker"),
            ("PAYMENT_SERVICE_TOKEN", "t"),
        ]))
        .unwrap_err();
        assert_eq!(error, ConfigError::Missing("PAYMENT_WEBHOOK_SECRET"));
        // A profile named like docker is not the docker profile.
        let config = Config::from_map(&env(&[("SPRING_PROFILES_ACTIVE", "dockerish")])).unwrap();
        assert_eq!(config.db.host, "localhost");
    }

    #[test]
    fn overrides_are_read_and_the_base_url_loses_trailing_slashes() {
        let config = Config::from_map(&env(&[
            ("SERVER_PORT", " 8080 "),
            ("BACKEND_BASE_URL", "http://backend:4001//"),
            (
                "SPRING_DATASOURCE_URL",
                "jdbc:postgresql://db:6543/shop?currentSchema=pay",
            ),
            ("SPRING_DATASOURCE_USERNAME", "app"),
            ("PAYMENT_THREE_DS_TIMEOUT", "PT1M"),
            ("PAYMENT_EVENTS_ENABLED", "false"),
            ("EVENTS_BROKER_CONCURRENCY", "4"),
            ("EVENTS_BROKER_ADDRESS", "other.events"),
            ("LOGGING_STRUCTURED_FORMAT_CONSOLE", " ECS "),
            ("TRACING_SAMPLING_PROBABILITY", " 0.25 "),
            ("TRACING_OTLP_ENDPOINT", "http://otel:4318/v1/traces"),
        ]))
        .unwrap();
        assert_eq!(config.port, 8080);
        assert_eq!(config.backend_base_url, "http://backend:4001");
        assert_eq!(
            (
                config.db.host.as_str(),
                config.db.port,
                config.db.database.as_str()
            ),
            ("db", 6543, "shop")
        );
        assert_eq!(config.db.schema, "pay");
        assert_eq!(config.db.username, "app");
        assert_eq!(config.three_ds_timeout, Duration::from_mins(1));
        assert!(!config.events_enabled);
        assert_eq!(config.broker.concurrency, 4);
        assert_eq!(config.broker.address, "other.events");
        assert!(config.ecs_logs);
        assert!((config.sampling_probability - 0.25).abs() < f64::EPSILON);
        assert_eq!(config.otlp_endpoint, "http://otel:4318/v1/traces");
    }

    #[test]
    fn actuator_exposure_follows_the_include_list() {
        let exposure = |value: &str| {
            let config = Config::from_map(&env(&[(
                "MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE",
                value,
            )]))
            .unwrap();
            (config.expose_health, config.expose_prometheus)
        };
        assert_eq!(exposure("*"), (true, true));
        assert_eq!(exposure("health"), (true, false));
        assert_eq!(exposure(" prometheus , info"), (false, true));
        assert_eq!(exposure(""), (false, false));
    }

    #[test]
    fn jdbc_url_edge_cases() {
        let url = parse_jdbc_url("jdbc:postgresql://db:5432").unwrap();
        assert_eq!((url.database.as_str(), url.schema), ("postgres", None));
        let url = parse_jdbc_url("jdbc:postgresql://db/app?ssl=false&currentSchema=a,b").unwrap();
        assert_eq!(url.schema.as_deref(), Some("a"));
        let url = parse_jdbc_url("jdbc:postgresql://db/app?currentSchema=").unwrap();
        assert_eq!(url.schema, None);
        assert_eq!(
            parse_jdbc_url("jdbc:postgresql://db:port/app"),
            Err("invalid port 'port'".to_owned())
        );
        assert_eq!(
            parse_jdbc_url("jdbc:postgresql://db:65536/app"),
            Err("invalid port '65536'".to_owned())
        );
        assert_eq!(
            parse_jdbc_url("jdbc:postgresql:///app"),
            Err("missing host".to_owned())
        );
        assert!(parse_jdbc_url("").is_err());
    }

    #[test]
    fn broker_url_edge_cases() {
        assert_eq!(
            parse_broker_url("(tcp://a:61616,tcp://b:61617)?ha=true"),
            Some(("a".into(), 61616))
        );
        assert_eq!(parse_broker_url("a:1"), Some(("a".into(), 1)));
        assert_eq!(parse_broker_url("tcp://a:1/path"), Some(("a".into(), 1)));
        assert_eq!(parse_broker_url("tcp://a"), None);
        assert_eq!(parse_broker_url("tcp://a:x"), None);
        assert_eq!(parse_broker_url("tcp://a:99999"), None);
    }

    #[test]
    fn debug_output_of_the_nested_configs_redacts_their_passwords() {
        let config = Config::from_map(&env(&[
            ("SPRING_DATASOURCE_PASSWORD", "db-pass"),
            ("SPRING_ARTEMIS_PASSWORD", "mq-pass"),
        ]))
        .unwrap();
        let db = format!("{:?}", config.db);
        let broker = format!("{:?}", config.broker);
        assert!(!db.contains("db-pass") && db.contains("***"), "{db}");
        assert!(
            !broker.contains("mq-pass") && broker.contains("***"),
            "{broker}"
        );
    }

    #[test]
    fn bug_mode_is_off_by_default_and_takes_every_boolean_spelling() {
        assert!(!Config::from_map(&env(&[])).unwrap().bug_mode);
        assert!(
            !Config::from_map(&env(&[("APP_BUG_MODE", " ")]))
                .unwrap()
                .bug_mode
        );
        for on in ["true", "ON", "yes", "1"] {
            assert!(
                Config::from_map(&env(&[("APP_BUG_MODE", on)]))
                    .unwrap()
                    .bug_mode
            );
        }
        for off in ["false", "Off", "no", "0"] {
            assert!(
                !Config::from_map(&env(&[("APP_BUG_MODE", off)]))
                    .unwrap()
                    .bug_mode
            );
        }
        assert_eq!(invalid(&[("APP_BUG_MODE", "maybe")]), "APP_BUG_MODE");
    }

    #[test]
    fn bug_mode_is_refused_in_production() {
        for deployment in ["production", " Production "] {
            let error = Config::from_map(&env(&[
                ("APP_BUG_MODE", "true"),
                ("APP_DEPLOYMENT", deployment),
            ]))
            .unwrap_err();
            assert_eq!(error, ConfigError::BugModeInProduction);
            assert_eq!(
                error.to_string(),
                "APP_BUG_MODE must be off in production: it plants defects for training"
            );
        }
        let production = Config::from_map(&env(&[("APP_DEPLOYMENT", "production")])).unwrap();
        assert!(!production.bug_mode);
        let local = Config::from_map(&env(&[
            ("APP_BUG_MODE", "true"),
            ("APP_DEPLOYMENT", "local"),
            ("SPRING_PROFILES_ACTIVE", "docker,demo"),
            ("PAYMENT_SERVICE_TOKEN", "t"),
            ("PAYMENT_WEBHOOK_SECRET", "s"),
        ]))
        .unwrap();
        assert!(local.bug_mode);
        assert!(
            Config::from_map(&env(&[("APP_BUG_MODE", "true")]))
                .unwrap()
                .bug_mode
        );
    }
}
