// SPDX-License-Identifier: MIT OR Apache-2.0

use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{Stream, StreamExt};
use p2panda_core::Topic;
use p2panda_sync::FromSync;
use ractor::{ActorRef, call};
use thiserror::Error;
use tokio::sync::{broadcast, oneshot};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::sync::actors::{ToSyncManager, ToTopicManager};

/// Handle to a sync stream.
///
/// The stream can be used to publish messages or to request a subscription.
#[derive(Debug)]
pub struct SyncHandle<M, E>
where
    M: Clone + Send + 'static,
    E: Clone + Send + 'static,
{
    topic: Topic,
    manager_ref: ActorRef<ToSyncManager<M, E>>,
    topic_manager_ref: ActorRef<ToTopicManager<M, E>>,
    has_closed: AtomicBool,
}

impl<M, E> SyncHandle<M, E>
where
    M: Clone + Send + 'static,
    E: Clone + Send + 'static,
{
    pub(crate) fn new(
        topic: Topic,
        manager_ref: ActorRef<ToSyncManager<M, E>>,
        topic_manager_ref: ActorRef<ToTopicManager<M, E>>,
    ) -> Self {
        Self {
            topic,
            manager_ref,
            topic_manager_ref,
            has_closed: AtomicBool::new(false),
        }
    }

    /// Publishes a message to the stream.
    pub fn publish(&self, data: M) -> Result<(), SyncHandleError<M, E>> {
        // This would likely be a critical failure for this stream handle, since we are unable to
        // send messages to the sync manager.
        self.topic_manager_ref
            .send_message(ToTopicManager::Publish(data))
            .map_err(Box::new)?;
        Ok(())
    }

    /// Subscribes to the stream.
    ///
    /// The returned `SyncSubscription` provides a means of receiving messages from
    /// the stream.
    pub async fn subscribe(&self) -> Result<SyncSubscription<E>, SyncHandleError<M, E>> {
        if let Some(stream) =
            call!(self.manager_ref, ToSyncManager::Subscribe, self.topic).map_err(Box::new)?
        {
            Ok(SyncSubscription::<E>::new(self.topic, stream))
        } else {
            Err(SyncHandleError::StreamNotFound)
        }
    }

    /// Returns the topic of the stream.
    pub fn topic(&self) -> Topic {
        self.topic
    }

    /// Manually starts sync session with given node.
    ///
    /// If there's no transport information for this node this action will fail.
    // TODO: Consider making this public, for this we would need to decide if we want to receive
    // the sync session events and status directly as a stream from the return type?
    #[cfg(test)]
    pub fn initiate_session(&self, node_id: crate::NodeId) {
        self.manager_ref
            .send_message(ToSyncManager::InitiateSync(self.topic, node_id))
            .unwrap();
    }

    /// Close the associated sync session gracefully.
    ///
    /// This method can be awaited to ensure that all sync-related state has been cleaned up.
    pub async fn close(&self) -> Result<(), SyncHandleError<M, E>> {
        let (reply, reply_rx) = oneshot::channel();

        self.manager_ref
            .send_message(ToSyncManager::Close(self.topic, reply))
            .map_err(Box::new)?;

        // Await the termination completion signal.
        let _ = reply_rx.await;
        self.has_closed.store(true, Ordering::Relaxed);

        Ok(())
    }
}

impl<M, E> Drop for SyncHandle<M, E>
where
    M: Clone + Send + 'static,
    E: Clone + Send + 'static,
{
    fn drop(&mut self) {
        let (reply, _reply_rx) = oneshot::channel();

        // Sending `ToSyncManager::Close` twice for the same topic in quick succession can cause
        // an error in the `TopicManager` actor; this occurs if a new topic stream is created
        // immediately after sending the `Close` instruction.
        //
        // The error case is clearer if we consider this example of the TopicManager queue:
        //
        // Close     -> cleans up all state for the topic
        // Create    -> sets up state for the topic
        // Close     -> cleans up all state for the topic
        // Subscribe -> returns an error because the expected state doesn't exist
        //
        // Only send the message here if a graceful closure has not been initiated from a higher
        // level.
        if !self.has_closed.load(Ordering::Relaxed) {
            // Ignore error here as the actor might already be dropped.
            let _ = self
                .manager_ref
                .send_message(ToSyncManager::Close(self.topic, reply));
        }
    }
}

/// Handle to a sync subscription.
///
/// The stream can be used to receive messages from the stream.
#[derive(Debug)]
pub struct SyncSubscription<E> {
    topic: Topic,
    // Messages sent directly from the topic manager.
    from_sync_rx: BroadcastStream<FromSync<E>>,
}

impl<E> SyncSubscription<E>
where
    E: Clone + Send + 'static,
{
    pub(crate) fn new(topic: Topic, from_sync_rx: broadcast::Receiver<FromSync<E>>) -> Self {
        Self {
            topic,
            from_sync_rx: BroadcastStream::new(from_sync_rx),
        }
    }

    /// Returns the topic of the stream.
    pub fn topic(&self) -> Topic {
        self.topic
    }
}

impl<E> Stream for SyncSubscription<E>
where
    E: Clone + Send + 'static,
{
    type Item = Result<FromSync<E>, BroadcastStreamRecvError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.from_sync_rx.poll_next_unpin(cx)
    }
}

#[derive(Debug, Error)]
pub enum SyncHandleError<M, E> {
    /// Messaging with internal actor via RPC failed.
    #[error(transparent)]
    ActorRpc(#[from] Box<ractor::RactorErr<ToSyncManager<M, E>>>),

    #[error(transparent)]
    Publish(#[from] Box<ractor::MessagingErr<ToTopicManager<M, E>>>),

    #[error("no stream exists for the given topic")]
    StreamNotFound,

    #[error(transparent)]
    Close(#[from] Box<ractor::MessagingErr<ToSyncManager<M, E>>>),
}
