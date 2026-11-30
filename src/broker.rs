//! Broker half of the event transport (`EVENTS_TRANSPORT=broker`, awesome-localstack
//! `docs/EVENT_BROKER_CONTRACT.md`). The Java service reads its queue with the Artemis core (JMS)
//! client, which has no Rust implementation. Artemis's default acceptor on the same port also
//! speaks AMQP 1.0, so this listener attaches an AMQP receiver to the same queue by its fully
//! qualified name, `<address>::<address>.payment-service`. The backend's JMS `TextMessage`s
//! arrive as an `AmqpValue` string body, the JMS properties as application properties.
//!
//! Each message is one feed event, handled by [`EventProcessor::process_delivered`]. Success is
//! settled `accepted`. Every failure (a body that is not text or not a feed event, a handler or
//! database error) is settled `modified` with `delivery-failed`, which Artemis treats like a
//! rolled-back JMS session: redelivery after 1, 2, 4 and 8 seconds, then `DLQ.<queue>`. A valid
//! `traceparent` property (the relay's `publish <type>` span) becomes the parent of the
//! `process <type>` span. The broker is not part of the health check; a lost connection is
//! retried every 5 seconds.

use std::sync::Arc;
use std::time::Duration;

use fe2o3_amqp::link::delivery::Delivery;
use fe2o3_amqp::sasl_profile::SaslProfile;
use fe2o3_amqp::types::messaging::{Body, Modified};
use fe2o3_amqp::types::primitives::{SimpleValue, Value};
use fe2o3_amqp::{Connection, Receiver, Session};

use crate::backend::FeedEvent;
use crate::config::BrokerConfig;
use crate::correlation;
use crate::events::{CONSUMER, EventProcessor};
use crate::supervise;

const RECOVERY_INTERVAL: Duration = Duration::from_secs(5);
const TRACEPARENT: &str = "traceparent";

/// `<address>::<address>.payment-service`: this service's queue by its fully qualified name.
#[must_use]
pub fn queue_of(address: &str) -> String {
    format!("{address}::{address}.{CONSUMER}")
}

/// Runs `concurrency` consumers on the queue until the task is aborted.
pub async fn run(config: BrokerConfig, processor: Arc<EventProcessor>) {
    let mut consumers = tokio::task::JoinSet::new();
    for index in 0..config.concurrency.max(1) {
        let config = config.clone();
        let processor = processor.clone();
        consumers.spawn(async move { consume(index, &config, &processor).await });
    }
    while consumers.join_next().await.is_some() {}
}

async fn consume(index: usize, config: &BrokerConfig, processor: &EventProcessor) {
    let queue = queue_of(&config.address);
    loop {
        // A panic while handling a message ends only this session: the unsettled delivery
        // goes back to the queue when the link drops, and the consumer reconnects.
        match supervise::catch(Box::pin(session(index, config, &queue, processor))).await {
            Ok(Ok(())) => tracing::warn!("Event broker link to {queue} closed; reconnecting"),
            Ok(Err(error)) => tracing::warn!(
                "Event broker unavailable ({error}); reconnecting to {queue} in {} s",
                RECOVERY_INTERVAL.as_secs()
            ),
            Err(panic) => tracing::error!(
                error = %panic,
                "Event broker consumer {index} panicked; reconnecting to {queue} in {} s",
                RECOVERY_INTERVAL.as_secs()
            ),
        }
        tokio::time::sleep(RECOVERY_INTERVAL).await;
    }
}

async fn session(
    index: usize,
    config: &BrokerConfig,
    queue: &str,
    processor: &EventProcessor,
) -> Result<(), String> {
    let url = format!("amqp://{}:{}", config.host, config.port);
    let mut connection = Connection::builder()
        .container_id(format!(
            "payment-service-rs-{index}-{}",
            uuid::Uuid::new_v4()
        ))
        .sasl_profile(SaslProfile::Plain {
            username: config.user.clone(),
            password: config.password.clone(),
        })
        .open(url.as_str())
        .await
        .map_err(|error| error.to_string())?;
    let mut session = Session::begin(&mut connection)
        .await
        .map_err(|error| error.to_string())?;
    let mut receiver = Receiver::builder()
        .name(format!("payment-service-{index}"))
        .source(queue)
        .attach(&mut session)
        .await
        .map_err(|error| error.to_string())?;
    tracing::info!("Listening for commerce events on {queue}");
    let result = loop {
        let delivery = match receiver.recv::<Body<Value>>().await {
            Ok(delivery) => delivery,
            Err(error) => break Err(error.to_string()),
        };
        let settled = if handle(&delivery, processor).await {
            receiver.accept(&delivery).await
        } else {
            receiver
                .modify(
                    delivery,
                    Modified {
                        delivery_failed: Some(true),
                        undeliverable_here: None,
                        message_annotations: None,
                    },
                )
                .await
        };
        if let Err(error) = settled {
            break Err(error.to_string());
        }
    };
    let _ = receiver.close().await;
    let _ = session.end().await;
    let _ = connection.close().await;
    result
}

/// True when the message was handled (or was a duplicate) and can be acknowledged.
async fn handle(delivery: &Delivery<Body<Value>>, processor: &EventProcessor) -> bool {
    let event = match parse(delivery) {
        Ok(event) => event,
        Err(error) => {
            correlation::scope(correlation::Correlation::default(), async {
                tracing::warn!(
                    "Event message rolled back for redelivery: IllegalArgumentException: {error}"
                );
            })
            .await;
            return false;
        }
    };
    match processor.process_delivered(&event).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!("Event message rolled back for redelivery: {error}");
            false
        }
    }
}

fn parse(delivery: &Delivery<Body<Value>>) -> Result<FeedEvent, String> {
    let message_id = delivery
        .message()
        .properties
        .as_ref()
        .and_then(|p| p.message_id.as_ref())
        .map_or_else(|| "?".to_owned(), |id| format!("{id:?}"));
    let Body::Value(value) = delivery.body() else {
        return Err(format!("Event message {message_id} is not a text message"));
    };
    let Value::String(text) = &value.0 else {
        return Err(format!("Event message {message_id} is not a text message"));
    };
    let json: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("Event message {message_id} is not a feed event: {error}"))?;
    let event = FeedEvent::from_json(&json)
        .map_err(|error| format!("Event message {message_id} is not a feed event: {error}"))?;
    if event.id.is_none() || event.kind.is_none() {
        return Err(format!("Event message {message_id} has no id or type"));
    }
    let traceparent = delivery
        .message()
        .application_properties
        .as_ref()
        .and_then(|properties| properties.0.get(TRACEPARENT))
        .and_then(|value| match value {
            SimpleValue::String(text) => Some(text.as_str()),
            _ => None,
        });
    Ok(parented_by(event, traceparent))
}

/// The event with the publish span of a valid `traceparent` as its parent; unchanged otherwise.
#[must_use]
pub fn parented_by(mut event: FeedEvent, traceparent: Option<&str>) -> FeedEvent {
    if let Some(parent) = correlation::parse_traceparent(traceparent) {
        event.trace_id = Some(parent.trace_id);
        event.span_id = Some(parent.parent_id);
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_is_addressed_by_its_fully_qualified_name() {
        assert_eq!(
            queue_of("awesome.commerce.events"),
            "awesome.commerce.events::awesome.commerce.events.payment-service"
        );
    }

    #[test]
    fn a_valid_relay_traceparent_becomes_the_parent() {
        let event = FeedEvent {
            sequence: 1,
            id: None,
            kind: None,
            order_id: None,
            data: serde_json::Value::Null,
            request_id: Some("r".into()),
            trace_id: Some("1".repeat(32)),
            span_id: Some("2".repeat(16)),
        };
        let parented = parented_by(
            event.clone(),
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        );
        assert_eq!(
            parented.trace_id.as_deref(),
            Some("0af7651916cd43dd8448eb211c80319c")
        );
        assert_eq!(parented.span_id.as_deref(), Some("b7ad6b7169203331"));
        assert_eq!(parented_by(event.clone(), Some("bogus")), event);
    }
}
