// SPDX-License-Identifier: MIT OR Apache-2.0

use std::fmt::Debug;
use std::marker::PhantomData;

use p2panda_core::{AnyOperation, Extensions, Hash, LogId, SeqNum, Topic, VerifyingKey};
use p2panda_store::logs::LogStore;
use p2panda_store::topics::TopicStore;

use ractor::thread_local::{ThreadLocalActor, ThreadLocalActorSpawner};

use crate::gossip::Gossip;
use crate::iroh_endpoint::Endpoint;
use crate::sync::actors::SyncManager;
use crate::sync::hooks::{SyncHooks, SyncHooksList};
use crate::sync::log_sync::session::LogSyncSessionBuilder;
use crate::sync::log_sync::{LOG_SYNC_PROTOCOL_ID, LogSync, LogSyncError};

pub struct Builder<S, L, E>
where
    S: LogStore<AnyOperation, VerifyingKey, L, SeqNum, Hash>
        + TopicStore<Topic, VerifyingKey, L>
        + Clone
        + Send
        + 'static,
    L: LogId + Debug + Send + 'static,
    E: Extensions + Send + Sync + 'static,
{
    store: S,
    endpoint: Endpoint,
    gossip: Gossip,
    hooks: SyncHooksList<Topic>,
    _marker: PhantomData<(L, E)>,
}

impl<S, L, E> Builder<S, L, E>
where
    S: LogStore<AnyOperation, VerifyingKey, L, SeqNum, Hash>
        + TopicStore<Topic, VerifyingKey, L>
        + Clone
        + Send
        + 'static,
    L: LogId + Debug + Send + 'static,
    E: Extensions + Send + Sync + 'static,
{
    pub fn new(store: S, endpoint: Endpoint, gossip: Gossip) -> Self {
        Self {
            store,
            endpoint,
            gossip,
            hooks: SyncHooksList::new(),
            _marker: PhantomData,
        }
    }

    /// Install hooks onto the sync manager.
    ///
    /// Sync hooks intercept the sync session establishment process.
    ///
    /// You can install multiple [`SyncHooks`] by calling this function multiple times. Order
    /// matters: hooks are invoked in the order they were installed onto the endpoint builder. Once
    /// a hook returns reject, further processing is aborted and other hooks won't be invoked.
    pub fn hooks(mut self, hook: impl SyncHooks<Handshake = Topic> + 'static + Clone) -> Self {
        self.hooks.push(hook);
        self
    }

    pub async fn spawn(self) -> Result<LogSync<S, L, E>, LogSyncError<E>> {
        let (actor_ref, _) = {
            let thread_pool = ThreadLocalActorSpawner::new();

            let args = (
                LOG_SYNC_PROTOCOL_ID.to_vec(),
                LogSyncSessionBuilder::new(self.store),
                self.endpoint,
                self.gossip,
                self.hooks,
            );

            SyncManager::spawn(None, args, thread_pool).await?
        };

        Ok(LogSync::new(actor_ref))
    }
}
