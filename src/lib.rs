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
pub mod supervise;
pub mod telemetry;

/// The payment state machine lives under [`model`] so that only it can change a payment's state.
pub use model::state_machine;

use std::sync::Arc;

use tokio::task::JoinSet;

use crate::app::App;
use crate::config::{Config, Transport};
use crate::events::EventProcessor;
use crate::settlement::SettlementJob;
use crate::supervise::{every, forever};

/// Starts the scheduled jobs and the broker listener that `config` switches on, each supervised
/// ([`crate::supervise`]).
pub fn start_background(config: &Config, app: &Arc<App>, jobs: &mut JoinSet<()>) {
    if config.settlement_enabled {
        let settlement = Arc::new(SettlementJob::new(app.clone()));
        every(jobs, "settlement", config.settlement_interval, move || {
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
        every(
            jobs,
            "payment-result retry",
            config.notifications_retry_interval,
            move || {
                let dispatcher = dispatcher.clone();
                async move {
                    if let Err(error) = dispatcher.dispatch_due().await {
                        tracing::warn!(error = %error, "Could not dispatch payment results");
                    }
                }
            },
        );
    }
    let processor = Arc::new(EventProcessor::new(app.clone()));
    match config.transport {
        Transport::Feed if config.events_enabled => {
            every(jobs, "event feed poll", config.poll_interval, move || {
                let processor = processor.clone();
                async move {
                    processor.poll().await;
                }
            });
        }
        Transport::Feed => {}
        Transport::Broker => {
            let broker = config.broker.clone();
            forever(jobs, "event broker listener", move || {
                broker::run(broker.clone(), processor.clone())
            });
        }
    }
}
