//! payment-service in Rust: simulated card payments for the Awesome Testing stack (a fake card
//! provider with deterministic test cards, 3-D Secure, asynchronous settlement, signed result
//! notifications to the backend and card refunds from the backend's commerce events). A port of
//! the Java service with the same HTTP contract, database schema and backend calls; see
//! `PORTING.md` for the deliberate differences.

pub mod app;
pub mod backend;
pub mod broker;
pub mod card;
pub mod clock;
pub mod config;
pub mod correlation;
pub mod db;
pub mod error;
pub mod events;
pub mod http;
pub mod jwt;
pub mod lenient;
pub mod logging;
pub mod metrics;
pub mod migrate;
pub mod model;
pub mod outbox;
pub mod payments;
pub mod refunds;
pub mod request;
pub mod settlement;
pub mod signature;
pub mod state_machine;
pub mod telemetry;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;

use crate::app::App;
use crate::config::{Config, Transport};
use crate::events::EventProcessor;
use crate::settlement::SettlementJob;

/// Runs `job` every `interval` after the previous run finished, first after one interval
/// (Spring's `@Scheduled(fixedDelay, initialDelay)`).
pub fn every<F, Fut>(jobs: &mut JoinSet<()>, interval: Duration, mut job: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    jobs.spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            job().await;
        }
    });
}

/// Starts the scheduled jobs and the broker listener that `config` switches on.
pub fn start_background(config: &Config, app: &Arc<App>, jobs: &mut JoinSet<()>) {
    if config.settlement_enabled {
        let settlement = Arc::new(SettlementJob::new(app.clone()));
        every(jobs, config.settlement_interval, move || {
            let settlement = settlement.clone();
            async move {
                if let Err(error) = settlement.settle_due().await {
                    tracing::error!(error = %error, "Settlement run failed");
                }
            }
        });
    }
    if config.notifications_retry_enabled {
        let dispatcher = app.dispatcher.clone();
        every(jobs, config.notifications_retry_interval, move || {
            let dispatcher = dispatcher.clone();
            async move {
                if let Err(error) = dispatcher.dispatch_due().await {
                    tracing::warn!(error = %error, "Could not dispatch payment results");
                }
            }
        });
    }
    let processor = Arc::new(EventProcessor::new(app.clone()));
    match config.transport {
        Transport::Feed if config.events_enabled => {
            every(jobs, config.poll_interval, move || {
                let processor = processor.clone();
                async move {
                    processor.poll().await;
                }
            });
        }
        Transport::Feed => {}
        Transport::Broker => {
            jobs.spawn(broker::run(config.broker.clone(), processor));
        }
    }
}
