//! Everything a request handler or background job needs, shared behind an `Arc`.

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;

use crate::backend::BackendClient;
use crate::clock::Clock;
use crate::config::Config;
use crate::jwt::TokenValidator;
use crate::metrics::Metrics;
use crate::outbox::Dispatcher;
use crate::signature::Signature;
use crate::telemetry::Telemetry;

pub struct App {
    pub pool: PgPool,
    pub clock: Arc<dyn Clock>,
    pub backend: BackendClient,
    pub signature: Signature,
    pub telemetry: Telemetry,
    pub metrics: Arc<Metrics>,
    pub dispatcher: Dispatcher,
    pub tokens: TokenValidator,
    pub settlement_delay: Duration,
    pub three_ds_timeout: Duration,
    pub expose_health: bool,
    pub expose_prometheus: bool,
    /// Pool limits for the `hikaricp_connections_max/min` gauges.
    pub pool_max: u32,
    pub pool_min: u32,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App").finish_non_exhaustive()
    }
}

impl App {
    /// Wires the service from `config`; starts the dispatcher's worker task.
    #[must_use]
    pub fn new(
        config: &Config,
        pool: PgPool,
        clock: Arc<dyn Clock>,
        telemetry: Telemetry,
    ) -> Arc<Self> {
        let metrics = Arc::new(Metrics::new());
        let backend = BackendClient::new(
            &config.backend_base_url,
            &config.service_token,
            config.backend_connect_timeout,
            config.backend_read_timeout,
            telemetry.clone(),
            metrics.clone(),
        );
        let signature = Signature::new(&config.webhook_secret);
        let dispatcher = Dispatcher::start(
            pool.clone(),
            backend.clone(),
            signature.clone(),
            clock.clone(),
            telemetry.clone(),
            metrics.clone(),
        );
        Arc::new(Self {
            tokens: TokenValidator::new(backend.clone(), config.jwks_refresh_interval),
            pool,
            clock,
            backend,
            signature,
            telemetry,
            metrics,
            dispatcher,
            settlement_delay: config.settlement_delay,
            three_ds_timeout: config.three_ds_timeout,
            expose_health: config.expose_health,
            expose_prometheus: config.expose_prometheus,
            pool_max: config.db.max_connections,
            pool_min: config.db.min_connections,
        })
    }
}
