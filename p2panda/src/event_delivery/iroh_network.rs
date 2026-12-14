// SPDX-License-Identifier: MIT OR Apache-2.0

//! `EventDelivery` trait implementation for `IrohNetwork`.
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::{Stream, StreamExt};
use p2panda_core::{AnyOperation, Operation, SigningKey, Topic, VerifyingKey};
use p2panda_net::gossip::{GossipHandle, GossipSubscription};
use p2panda_net::iroh_network::{IrohNetwork, IrohNetworkConfig, IrohNetworkError};
use p2panda_net::sync::authoriser::SyncBlockList;
use p2panda_net::sync::{SyncHandle, SyncSubscription};
use p2panda_store::SqliteStore;
use p2panda_sync::FromSync;
use p2panda_sync::protocols::Metrics;
use p2panda_sync::protocols::TopicLogSyncEvent;
use thiserror::Error;
use tokio_stream::wrappers::BroadcastStream;
use tracing::warn;

use crate::event_delivery::traits::{
    EventDelivery, EventDeliveryEphemeralPublisher, EventDeliveryEphemeralSubscription,
    EventDeliveryPublisher, EventDeliverySubscription,
};
use crate::event_delivery::types::{
    EphemeralSubscriptionItem, EventDeliveryOperation, SubscriptionItem,
};
use crate::node::CreateStreamError;
use crate::operation::Extensions;
use crate::streams::SystemEvent;

pub struct IrohEventDeliveryBuilder {
    config: IrohNetworkConfig,
    signing_key: SigningKey,
    store: SqliteStore,
    sync_block_list: SyncBlockList,
}

impl IrohEventDeliveryBuilder {
    pub fn new(
        config: IrohNetworkConfig,
        signing_key: SigningKey,
        store: SqliteStore,
        sync_block_list: SyncBlockList,
    ) -> Self {
        IrohEventDeliveryBuilder {
            config,
            signing_key,
            store,
            sync_block_list,
        }
    }

    pub async fn spawn(self) -> Result<IrohEventDelivery, IrohNetworkError<Extensions>> {
        let inner: IrohNetwork<Extensions> = IrohNetwork::spawn(
            self.config,
            self.signing_key,
            self.store,
            self.sync_block_list,
        )
        .await?;

        Ok(IrohEventDelivery { inner })
    }
}

pub struct IrohEventDelivery {
    inner: IrohNetwork<Extensions>,
}

#[derive(Debug, Error)]
#[error("iroh event delivery error: {0}")]
pub struct IrohEventDeliveryError(String);

impl EventDelivery for IrohEventDelivery {
    const PROVENANCE: &'static str = "iroh";

    type Publisher = IrohStreamPublisher;
    type Subscription = IrohStreamSubscription;

    type EphemeralPublisher = IrohEphemeralStreamPublisher;
    type EphemeralSubscription = IrohEphemeralStreamSubscription;

    type SystemEvent = SystemEvent;
    type Error = CreateStreamError;

    async fn stream(
        &self,
        topic: impl Into<Topic>,
    ) -> Result<(Self::Publisher, Self::Subscription), Self::Error> {
        let topic = topic.into();

        // TODO: What to do about duplicate topic streams?
        // Do we hold all active sync handles on `IrohEventDelivery`?
        // Then what do we do about clean-up?
        //   - Look at adz' drop impls

        // TODO: Expose option to configure live_mode parameter.
        let sync_handle = self
            .inner
            .log_sync
            .stream(topic, true)
            .await
            .map_err(|err| CreateStreamError(err.to_string()))?;
        let subscription = sync_handle
            .subscribe()
            .await
            .map_err(|err| CreateStreamError(err.to_string()))?;

        let publisher = IrohStreamPublisher {
            topic,
            tx: sync_handle,
        };
        let subscription = IrohStreamSubscription {
            topic,
            rx: subscription,
        };

        Ok((publisher, subscription))
    }

    async fn stream_from(
        &self,
        _topic: impl Into<Topic>,
        _from: crate::streams::StreamFrom,
    ) -> Result<(Self::Publisher, Self::Subscription), Self::Error> {
        // SEE: p2panda/src/node.rs L:352 `stream_from_inner()`.
        todo!()
    }

    async fn ephemeral_stream(
        &self,
        topic: impl Into<Topic>,
    ) -> Result<(Self::EphemeralPublisher, Self::EphemeralSubscription), Self::Error> {
        let topic = topic.into();

        let gossip_handle = self
            .inner
            .gossip
            .stream(topic)
            .await
            .map_err(|err| CreateStreamError(err.to_string()))?;
        let subscription = gossip_handle.subscribe();

        let ephemeral_publish_tx = IrohEphemeralStreamPublisher {
            topic,
            tx: gossip_handle,
        };
        let ephemeral_subscription = IrohEphemeralStreamSubscription {
            topic,
            rx: subscription,
        };

        Ok((ephemeral_publish_tx, ephemeral_subscription))
    }

    async fn event_stream(
        &self,
    ) -> Result<impl Stream<Item = Self::SystemEvent>, CreateStreamError> {
        // TODO: Consider more event types (e.g. sync block list events).
        let discovery_events = self
            .inner
            .discovery
            .events()
            .await
            .map_err(|err| CreateStreamError(err.to_string()))?;
        let discovery_stream = BroadcastStream::new(discovery_events);
        let discovery_stream: Pin<Box<dyn Stream<Item = SystemEvent> + Send>> = Box::pin(
            discovery_stream
                .filter_map(|event| async { event.ok().map(SystemEvent::Discovery) })
                .boxed(),
        );

        Ok(discovery_stream)
    }
}

#[derive(Debug)]
pub struct IrohStreamPublisher {
    topic: Topic,
    tx: SyncHandle<Operation<Extensions>, TopicLogSyncEvent<Extensions>>,
}

impl EventDeliveryPublisher for IrohStreamPublisher {
    type Error = IrohEventDeliveryError;

    fn topic(&self) -> Topic {
        self.topic
    }

    fn poll_send(
        &self,
        _ctx: &mut Context,
        operation: AnyOperation,
    ) -> Poll<Result<(), Self::Error>> {
        let operation = operation.try_into().expect("already validated extensions");
        if let Err(err) = self.tx.publish(operation) {
            warn!("iroh event delivery send failed: {}", err);
        }

        Poll::Ready(Ok(()))
    }
}

#[derive(Debug)]
pub struct IrohStreamSubscription {
    topic: Topic,
    rx: SyncSubscription<TopicLogSyncEvent<Extensions>>,
}

impl EventDeliverySubscription for IrohStreamSubscription {
    type Error = IrohEventDeliveryError;

    type Metadata = IrohOperationMetadata;
    type StatusUpdate = TopicLogSyncEvent<Extensions>;

    fn topic(&self) -> Topic {
        self.topic
    }

    fn poll_recv(
        &mut self,
        ctx: &mut Context,
    ) -> Poll<Result<SubscriptionItem<Self::Metadata, Self::StatusUpdate>, Self::Error>> {
        match self.rx.poll_next_unpin(ctx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(Err(IrohEventDeliveryError(
                "iroh network channel closed".to_string(),
            ))),
            Poll::Ready(Some(Err(err))) => {
                Poll::Ready(Err(IrohEventDeliveryError(err.to_string())))
            }
            Poll::Ready(Some(Ok(FromSync {
                session_id,
                remote,
                event,
            }))) => {
                if let TopicLogSyncEvent::OperationReceived { operation, metrics } = event {
                    let metadata = IrohOperationMetadata {
                        session_id,
                        remote,
                        metrics,
                    };

                    let operation = AnyOperation::from(*operation);
                    let boxed_operation = Box::new(operation);

                    Poll::Ready(Ok(SubscriptionItem::Operation {
                        operation: Box::new(EventDeliveryOperation::Plaintext(boxed_operation)),
                        metadata,
                    }))
                } else {
                    // NOTE: For now we simply reuse the underlying `TopicLogSyncEvent`.
                    Poll::Ready(Ok(SubscriptionItem::StatusUpdate(event)))
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct IrohEphemeralStreamPublisher {
    topic: Topic,
    tx: GossipHandle,
}

impl EventDeliveryEphemeralPublisher for IrohEphemeralStreamPublisher {
    type Error = IrohEventDeliveryError;

    fn topic(&self) -> Topic {
        self.topic
    }

    fn poll_send(&self, _ctx: &mut Context, message: Vec<u8>) -> Poll<Result<(), Self::Error>> {
        let tx = self.tx.clone();

        tokio::spawn(async move {
            let _ = tx.publish(message).await;
        });

        Poll::Ready(Ok(()))
    }
}

#[derive(Debug)]
pub struct IrohEphemeralStreamSubscription {
    topic: Topic,
    rx: GossipSubscription,
}

impl EventDeliveryEphemeralSubscription for IrohEphemeralStreamSubscription {
    type Error = IrohEventDeliveryError;

    type Message = Vec<u8>;

    fn topic(&self) -> Topic {
        self.topic
    }

    fn poll_recv(
        &mut self,
        ctx: &mut Context,
    ) -> Poll<Result<EphemeralSubscriptionItem<Self::Message>, Self::Error>> {
        match self.rx.poll_next_unpin(ctx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(Err(IrohEventDeliveryError(
                "iroh network channel closed".to_string(),
            ))),
            Poll::Ready(Some(Err(err))) => {
                Poll::Ready(Err(IrohEventDeliveryError(err.to_string())))
            }
            Poll::Ready(Some(Ok(msg_bytes))) => {
                Poll::Ready(Ok(EphemeralSubscriptionItem::Message(msg_bytes)))
            }
        }
    }
}

/// Metadata for operations synced via iroh event delivery.
#[derive(Debug)]
#[allow(unused)]
pub struct IrohOperationMetadata {
    session_id: u64,
    remote: VerifyingKey,
    metrics: Metrics,
}

#[allow(unused)]
impl IrohOperationMetadata {
    /// Sync session identifier.
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Remote node identifier.
    ///
    /// This is the node from which the operation was received.
    pub fn remote(&self) -> VerifyingKey {
        self.remote
    }

    /// Metrics for the sync session associated with this operation.
    pub fn metrics(&self) -> Metrics {
        self.metrics.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use p2panda_core::test_utils::setup_logging;
    use p2panda_core::{AnyOperation, SigningKey, Topic};
    use p2panda_net::discovery::DiscoveryEvent;
    use p2panda_net::iroh_network::IrohNetworkConfig;
    use p2panda_net::sync::authoriser::SyncBlockList;
    use p2panda_store::SqliteStore;
    use tokio_stream::StreamExt;

    use crate::event_delivery::iroh_network::IrohEventDeliveryBuilder;
    use crate::event_delivery::traits::{
        EventDelivery, EventDeliveryPublisher, EventDeliverySubscription,
    };
    use crate::event_delivery::types::{EventDeliveryOperation, SubscriptionItem};
    use crate::operation::{Extensions, LogId};
    use crate::streams::SystemEvent;

    fn forge_any_operation(signing_key: SigningKey, msg: String) -> AnyOperation {
        use p2panda_core::{Body, Header, Operation};

        let body = Body::from_bytes(msg.as_bytes());
        let extensions = Extensions::builder(LogId::from_topic(Topic::random())).build();
        let header = Header::builder()
            .body(&body)
            .build(&signing_key, extensions);

        let operation = Operation {
            hash: header.hash(),
            header,
            body: Some(body),
        };

        operation.into()
    }

    #[tokio::test]
    async fn event_delivery_event_stream() {
        setup_logging();

        let config = IrohNetworkConfig::default();
        let sync_block_list = SyncBlockList::new();

        let panda_key = SigningKey::generate();
        let quoll_key = SigningKey::generate();

        let panda_store = SqliteStore::temporary().await;
        let quoll_store = SqliteStore::temporary().await;

        let panda_builder = IrohEventDeliveryBuilder::new(
            config.clone(),
            panda_key.clone(),
            panda_store,
            sync_block_list.clone(),
        );
        let quoll_builder =
            IrohEventDeliveryBuilder::new(config, quoll_key, quoll_store, sync_block_list);

        let topic = Topic::random();

        let panda = panda_builder.spawn().await.unwrap();
        let quoll = quoll_builder.spawn().await.unwrap();

        let (panda_tx, _panda_rx) = panda.stream(topic).await.unwrap();

        let panda_op = forge_any_operation(panda_key.clone(), "quoll on a roll".to_string());
        std::future::poll_fn(|cx| panda_tx.poll_send(cx, panda_op.clone()))
            .await
            .unwrap();

        let (_quoll_tx, _quoll_rx) = quoll.stream(topic).await.unwrap();

        let mut panda_event_stream = panda.event_stream().await.unwrap();

        let mut received_event = false;

        while let Some(event) = panda_event_stream.next().await {
            if let SystemEvent::Discovery(DiscoveryEvent::SessionStarted { .. }) = event {
                received_event = true;
                break;
            }
        }

        assert!(received_event);
    }

    #[tokio::test]
    async fn iroh_event_delivery_api() {
        setup_logging();

        let config = IrohNetworkConfig::default();
        let sync_block_list = SyncBlockList::new();

        let panda_key = SigningKey::generate();
        let quoll_key = SigningKey::generate();

        let panda_store = SqliteStore::temporary().await;
        let quoll_store = SqliteStore::temporary().await;

        let panda_builder = IrohEventDeliveryBuilder::new(
            config.clone(),
            panda_key.clone(),
            panda_store,
            sync_block_list.clone(),
        );
        let quoll_builder =
            IrohEventDeliveryBuilder::new(config, quoll_key, quoll_store, sync_block_list);

        let topic = Topic::random();

        let panda = panda_builder.spawn().await.unwrap();
        let quoll = quoll_builder.spawn().await.unwrap();

        let (panda_tx, _panda_rx) = panda.stream(topic).await.unwrap();
        assert_eq!(panda_tx.topic(), topic);

        let panda_op = forge_any_operation(panda_key.clone(), "quoll up a poll".to_string());
        // TODO: Implement `send()` convenience method for `IrohStreamPublisher`.
        std::future::poll_fn(|cx| panda_tx.poll_send(cx, panda_op.clone()))
            .await
            .unwrap();

        let (_quoll_tx, mut quoll_rx) = quoll.stream(topic).await.unwrap();

        let mut received: Option<AnyOperation> = None;

        while let Ok(item) = std::future::poll_fn(|cx| quoll_rx.poll_recv(cx)).await {
            if let SubscriptionItem::Operation { operation: op, .. } = item {
                if let EventDeliveryOperation::Plaintext(inner_op) = *op {
                    received = Some(*inner_op);
                    break;
                }
            }
        }

        let received = received.expect("quoll should have received operation");
        assert_eq!(panda_op, received);
    }
}
