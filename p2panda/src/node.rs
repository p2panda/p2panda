// SPDX-License-Identifier: MIT OR Apache-2.0

use std::fmt::Debug;
use std::sync::Mutex;

use futures_util::Stream;
use p2panda_core::Topic;
use p2panda_core::rng::Rng;
use p2panda_net::iroh_endpoint::RelayUrl;
use p2panda_net::sync::authoriser::SyncBlockList;
use p2panda_net::{NetworkId, NodeId};
use p2panda_spaces::{Config as SpacesConfig, GroupId, SpaceId};
use p2panda_store::sqlite::{SqliteError, SqliteStore, SqliteStoreBuilder};
use p2panda_store::topics::TopicStore;
use p2panda_store::tx;
use p2panda_stream::hooks::ProcessorHooksList;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

pub use crate::builder::NodeBuilder;
use crate::credentials::Credentials;
use crate::debouncer::Debouncer;
use crate::egress::{DispatchError, Egress, StreamType};
use crate::forge::{Forge, OperationForge};
use crate::hooks::RepairHook;
use crate::network::{Network, NetworkConfig, NetworkError};
use crate::spaces::repair::{RepairCommandError, RepairTask};
use crate::spaces::types::{NoBody, SpacesManager, SpacesManagerError};
use crate::spaces::{
    AccessLevel, ActorId, Group, GroupSubscription, KeyBundleTask, Member, MemberError,
    PendingGroup, PendingMember, PendingSpace, Space, SpaceSubscription, SyncAuthoriserHook,
    actor_to_topic, dispatch_spaces_events, group_stream, is_group, member_log_id,
    pending_group_stream, pending_spaces_stream, spaces_manager, spaces_stream, to_initial_members,
};
use crate::streams::{
    EphemeralStreamPublisher, EphemeralStreamSubscription, Event, ImportError, Pipeline,
    StreamFrom, StreamPublisher, StreamSubscription, SystemEvent, TaskTracker, ephemeral_stream,
    event_stream, processed_stream,
};

static_assertions::assert_impl_all!(Node: Send, Sync);

/// Node API with methods to establish ephemeral and eventually consistent topic streams.
#[derive(Debug)]
pub struct Node {
    config: Config,
    store: SqliteStore,
    forge: OperationForge,
    credentials: Credentials,
    tasks: TaskTracker,
    network: Network,
    spaces_manager: SpacesManager,
    egress: Egress,
    #[allow(unused)]
    key_bundle_task: KeyBundleTask,
    repair_task: RepairTask,
    events_tx: broadcast::Sender<SystemEvent>,
    events_rx: Mutex<broadcast::Receiver<SystemEvent>>,
    sync_block_list: SyncBlockList,
}

impl Node {
    /// Returns the builder for a `Node`.
    pub fn builder() -> NodeBuilder {
        NodeBuilder::new()
    }

    /// Spawns a `Node` using default configuration parameters.
    ///
    /// A [`SpawnError`] is returned if spawning is unsuccessful due to a network or store-related
    /// failure.
    pub async fn spawn() -> Result<Self, SpawnError> {
        // Initialises an in-memory SQLite database.
        let store = SqliteStoreBuilder::memory().build().await?;

        // Generate random keys.
        let credentials = Credentials::generate();

        // Use default config, this will _not_ include a bootstrap and relay and reduces the
        // functionality of p2panda to only work on local-area networks.
        let config = Config::default();

        Node::spawn_inner(config, store, credentials, Rng::default()).await
    }

    pub(crate) async fn spawn_inner(
        config: Config,
        store: SqliteStore,
        credentials: Credentials,
        mut rng: Rng,
    ) -> Result<Self, SpawnError> {
        let forge = OperationForge::new(credentials.clone(), store.clone());

        let sync_block_list = SyncBlockList::new();
        sync_block_list.permissive().await;

        let network = Network::spawn(
            config.network.clone(),
            credentials.node_signing_key(),
            Rng::from_rng(&mut rng),
            store.clone(),
            sync_block_list.clone(),
        )
        .await?;

        let spaces_manager = spaces_manager(
            forge.clone(),
            credentials.clone(),
            store.clone(),
            // TODO: Expose -spaces configuration to public API.
            SpacesConfig::default(),
            Rng::from_rng(&mut rng),
        )?;

        let egress = Egress::new();
        let tasks = TaskTracker::new();

        // Spawn background tasks which run for the duration of the whole program.
        let key_bundle_task = KeyBundleTask::spawn(spaces_manager.clone(), egress.handle()).await;

        // Spawn repair task for keeping all spaces and groups up-to-date with local changes.
        let repair_task = RepairTask::spawn(
            spaces_manager.clone(),
            store.clone(),
            egress.clone(),
            Debouncer::default(),
        );

        let (events_tx, events_rx) = broadcast::channel::<SystemEvent>(256);

        Ok(Node {
            config,
            store,
            forge,
            credentials,
            tasks,
            network,
            spaces_manager,
            egress,
            key_bundle_task,
            repair_task,
            events_tx,
            events_rx: Mutex::new(events_rx),
            sync_block_list,
        })
    }

    /// Returns a publisher and stateful subscriber for an eventually consistent event stream of
    /// messages over the given topic.
    ///
    /// This API is inspired by the principles of "event streaming", combined with eventually
    /// consistent "local-first" and causally ordered events.
    ///
    /// ## Event types
    ///
    /// Items emitted from the stream include application messages (delivered on top of p2panda's
    /// "operation" append-only log data-type), error and system events, for example about the sync
    /// session taking place on the networking layer.
    ///
    /// ## Event processing
    ///
    /// Every operation running through the subscription stream gets processed by an internal "event
    /// processing pipeline". This concerns the system-layer, meaning the internal p2panda
    /// append-only log `Operation` data-type and internal processors to derive state from these
    /// operations. Here we check the log-integrity, prune the log on demand, order operations
    /// causally and more.
    ///
    /// After this we're forwarding the message to the application-layer, with a bunch of meta data
    /// and debugging info attached.
    ///
    /// Applications usually want to further process the received events from the stream, for
    /// example validating the application specific message format to then finally change the state.
    ///
    /// These application messages can be deltas of CRDTs (Conflict-Free Replicated Data-Types) or
    /// concrete events, such as "move pawn to E4" in a chess-game. Usually applying these state
    /// transitions will lead to a new "materialization" of the application's state which is
    /// persisted in the app's database.
    ///
    /// This streaming API has a *at least once* guarantee, meaning that events can occur more than
    /// once. Any processing system needs to have an idempotency guarantee or account for tracking
    /// processed events.
    ///
    /// Events are automatically acknowledged by default and re-played when not acked on app-start,
    /// read further below for more details on the stateful design of stream subscribers, cursors
    /// and acknowledgments.
    ///
    /// ```text
    ///               ┌────────────────────────────────────────────┐
    ///               │                                            │   APPLICATION
    ///               │               User interface               │   (example)
    ///               │                                            │
    ///               └───▲────────────────────────────────────┬───┘
    ///                   │                                    ▼
    ///           ┌───────┼───────┐                       User Action
    ///           │               │                            │
    ///           │   Database    │                            │
    ///           │               │                            │
    ///           └───────────▲───┘                            │
    ///                       │                                │
    ///      Acknowledge      │                                │
    ///     ┌─────────┐       │                                │
    ///     │         │       │                                │
    ///     │     ┌───┼───────┼───┐                            │
    ///     │     │               │                            │
    ///     │     │  Application  │                            │
    ///     │     │  Stream       │                            │ Command
    ///     │     │  Processing   │                      ┌─────▼──────┐
    ///     │     │               │                      │Create Event│
    ///     │     │               │                      └─────┬──────┘
    ///     │     └───────▲───────┘                            │
    ///     │             │                                    │
    ///     │             │                                    │
    ///     │             │ rx                                 │ tx
    ///     │             │                                    │
    /// ────┼─────────────┼────────────────────────────────────┼──────────────────
    ///     │             │                                    │            SYSTEM
    ///     │     ┌───────┼───────┐                            │
    ///     │     │               │                            │ Publish
    ///     │     │               │           ┌────────────────▼─────────────────┐
    ///     │     │   System      │           │Create & sign p2panda operation w.│
    ///     │     │   Stream      │           │"message" payload from application│
    ///     │     │   Processing  │           └────────────────┬─────────────────┘
    ///     │     │               │                            │
    /// ┌───▼───┐ │               │                            │
    /// │ Acked │ │               │                            │
    /// │ State │ │               │                            │
    /// └───┬───┘ │               │                            │
    ///     └─────┤               │                            │
    ///           └───────▲───────┘                            │
    ///                   │                                    │
    ///                   │                                    │
    ///                   │◄───────────────────────────────────┤
    ///                   │                                    │
    ///                   │                                    │
    ///                   │ Receive from other nodes           │ Publish
    ///                   │                                    │
    ///               ┌───┼────────────────────────────────────▼──┐
    ///               │                                           │
    ///               │                p2p network                │
    ///               │                                           │
    ///               └───────────────────────────────────────────┘
    /// ```
    ///
    /// Locally created operations (via the stream publisher) are processed by the same pipeline. It
    /// is possible to await the processing result which can be useful for some applications if they
    /// want to block UI components etc.
    ///
    /// ```rust
    /// # use p2panda_core::Topic;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let topic = Topic::random();
    /// # let node = p2panda::builder().spawn().await?;
    /// #
    /// let (tx, _) = node.stream::<String>(topic).await?;
    ///
    /// // Publish a message, internally this creates an "operation" which needs to be processed.
    /// let processing = tx.publish("I'm being processed soon!".into()).await?;
    ///
    /// // The hash of the created operation is directly available.
    /// let hash = processing.hash();
    ///
    /// // We can optionally await the result of the processor.
    /// let result = processing.await?;
    /// assert!(result.is_completed());
    /// assert!(!result.is_failed());
    /// #
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// ## Stateful subscriptions and acknowledgments
    ///
    /// The returned [`StreamSubscription`] is stateful and keeps track of already acknowledged
    /// operations by persisting them in the local SQLite database. Operations which have not been
    /// acknowledged yet will be automatically re-played when this stream is created again.
    ///
    /// By default all events are automatically acknowledged. Use [`AckPolicy`] to change this
    /// behaviour when configuring the node. It is recommended to switch to a manual policy and
    /// explicitly acknowledge events _after_ processing them on application-layer was successful
    /// (see diagram above). Like this applications can ensure every event is at least processed
    /// once, guaranteeing resiliance in the context of application crashes.
    ///
    /// The topic is used to identify each stream's state, which is why only one stream can be
    /// active per topic. Creating another one returns [`CreateStreamError::AlreadySubscribed`]
    /// until the publisher and subscription of the active stream are both dropped.
    ///
    /// Applications _never_ acknowledge events which only concern system-level state (for example
    /// pruning events without a payload, key agreement "control messages" etc.), these are _always_
    /// acknowledged automatically after they've been processed successfully, independent of the
    /// chosen ack policy.
    ///
    /// ## Crash Resiliance & Re-plays
    ///
    /// Un-acknowledged ("nacked") events are automatically re-played when a stream is created by
    /// default. This gives us the "at least once" guarantee, making sure no events get lost, even
    /// when facing system crashes or other unexpected exits (for example a user moving a mobile
    /// application into the background, interrupting all current processing).
    ///
    /// With the [`Node::stream_from`] method we can further determine the behaviour of re-plays.
    /// For example we can begin streaming from a custom "cursor" position on or request to stream
    /// _all_ currently known events for this topic from the start. All of these tools allow for
    /// different patterns of application state materialization, rolling out breaking changes,
    /// updates, etc.
    ///
    /// Please note that this can be a destructive action as it will _replace_ and persist the
    /// current acked stream state with the new arguments.
    ///
    /// ## System-level failures
    ///
    /// In most cases application developers will not need to deal with the system-level event
    /// processing part. However, in rare cases (bugs, critical failures, etc.) processing an event,
    /// re-playing or acknowledging it might have failed.
    ///
    /// Usually these situations are connected to system failure (running out of resource like
    /// hard-disc space) or bugs in p2panda. Since failed system-level events are not acknowledged,
    /// they will be automatically replayed when the application starts again. If the underlying
    /// cause of the error was not fixed by that, then you might want to consult if any patches have
    /// been made in p2panda.
    pub async fn stream<M>(
        &self,
        topic: impl Into<Topic>,
    ) -> Result<(StreamPublisher<M>, StreamSubscription<M>), CreateStreamError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        self.stream_from(topic, StreamFrom::Frontier, None).await
    }

    /// Eventually consistent publish and subscribe stream of messages from a given position.
    ///
    /// Use [`StreamFrom`] to determine the starting position of the subscription stream.
    ///
    /// See [`Node::stream`] for further information.
    pub async fn stream_from<M>(
        &self,
        topic: impl Into<Topic>,
        from: StreamFrom,
        custom_cursor_name: Option<String>,
    ) -> Result<(StreamPublisher<M>, StreamSubscription<M>), CreateStreamError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        self.stream_from_inner(
            topic,
            from,
            StreamType::Topic,
            ProcessorHooksList::new(),
            custom_cursor_name,
        )
        .await
    }

    // TODO: This should be a proper TopicStream-builder.
    async fn stream_from_inner<M>(
        &self,
        topic: impl Into<Topic>,
        from: StreamFrom,
        stream_type: StreamType,
        post_pipeline_hooks: ProcessorHooksList<Event>,
        custom_cursor_name: Option<String>,
    ) -> Result<(StreamPublisher<M>, StreamSubscription<M>), CreateStreamError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        let live_mode = true;
        let topic = topic.into();

        // Register this stream as processing and delivery layer in the egress, all locally created
        // operations for this topic will arrive here.
        //
        // This needs to happen before creating the sync handle, as dropping it on failure would
        // close the sync session of the already active stream.
        let egress_processing_rx = self
            .egress
            .register_processing(topic, stream_type)
            .map_err(|_| CreateStreamError::AlreadySubscribed(topic))?;

        let egress_delivery_rx = self
            .egress
            .register_delivery(topic, stream_type)
            .map_err(|_| CreateStreamError::AlreadySubscribed(topic))?;

        let sync_handle = self
            .network
            .log_sync
            .stream(topic, live_mode)
            .await
            .map_err(|err| CreateStreamError::Internal(err.to_string()))?;

        let pipeline = Pipeline::new(
            topic,
            self.store.clone(),
            self.tasks.clone(),
            self.spaces_manager.clone(),
            self.egress.handle(),
            post_pipeline_hooks,
        );

        let (tx, rx) = processed_stream(
            topic,
            stream_type,
            self.config.ack_policy,
            sync_handle,
            self.store.clone(),
            self.forge.clone(),
            pipeline,
            self.events_tx.clone(),
            from,
            custom_cursor_name,
            self.egress.handle(),
            egress_processing_rx,
            egress_delivery_rx,
        )
        .await?;

        Ok((tx, rx))
    }

    /// Returns a publisher and subscriber pair for an ephemeral stream of messages over the given
    /// topic.
    ///
    /// Messages sent or received on this stream will not be persisted in local storage. Only
    /// currently online and reachable nodes will receive published messages.
    ///
    /// Message payloads are signed providing integrity and provenance guarantees, plus making sure
    /// each message is unique with the help of a timestamp.
    pub async fn ephemeral_stream<M>(
        &self,
        topic: impl Into<Topic>,
    ) -> Result<(EphemeralStreamPublisher<M>, EphemeralStreamSubscription<M>), CreateStreamError>
    where
        M: Serialize + for<'a> Deserialize<'a>,
    {
        let topic = topic.into();
        let handle = self
            .network
            .gossip
            .stream(topic)
            .await
            .map_err(|err| CreateStreamError::Internal(err.to_string()))?;

        Ok(ephemeral_stream(topic, self.credentials.clone(), handle))
    }

    /// Returns a stream of system events.
    ///
    /// System events include all system or network-related events, such as space membership
    /// changes or discovery events, which are not associated with a specific topic.
    ///
    /// Any events generated before this method is called will _not_ be emitted. Therefore, it's
    /// recommended to call `event_stream()` right after the `Node` is spawned if you wish to
    /// observe network behaviour throughout the lifetime of the `Node`.
    pub async fn event_stream(
        &self,
    ) -> Result<impl Stream<Item = SystemEvent> + Send + Unpin + 'static, CreateStreamError> {
        let sync_block_events = self.sync_block_list.events().await;

        let discovery_events = self
            .network
            .discovery
            .events()
            .await
            .map_err(|err| CreateStreamError::Internal(err.to_string()))?;

        let system_events = self.resubscribe_event_stream();

        Ok(event_stream(
            system_events,
            sync_block_events,
            discovery_events,
        ))
    }

    fn resubscribe_event_stream(&self) -> broadcast::Receiver<SystemEvent> {
        let mut current = self.events_rx.lock().expect("mutex poisoned");
        let resubscribed = current.resubscribe();

        // Return current mpmc instance instead of the new one from resubscribing, otherwise we'll
        // loose items in the current channel buffer.
        std::mem::replace(&mut *current, resubscribed)
    }

    /// Get a member by id.
    ///
    /// Returns a `PendingMember` handle which can be awaited until a valid key bundle of the
    /// member was received.
    pub fn member(&self, member_id: impl Into<ActorId>) -> PendingMember {
        PendingMember {
            inner: self.spaces_manager.member(member_id),
        }
    }

    /// Register a member with long-term key bundle material which was provided through another
    /// channel (QR code scan etc.).
    pub async fn register_member(&self, member: Member) -> Result<(), MemberError> {
        let member: p2panda_spaces::member::AuthenticatedMember = member.into();
        self.spaces_manager.register_member(&member).await?;

        Ok(())
    }

    /// Subscribe to an existing group.
    ///
    /// Returns a `PendingGroup` handle and the group's event stream. The handle can be awaited
    /// until the group is known or we've joined it, to then access the group API.
    pub async fn group(
        &self,
        group_id: impl Into<GroupId>,
    ) -> Result<(PendingGroup, GroupSubscription), SubscribeGroupError> {
        self.group_from(group_id, StreamFrom::Frontier).await
    }

    /// Subscribe to an existing group and stream events starting from a given point.
    pub async fn group_from(
        &self,
        group_id: impl Into<GroupId>,
        from: StreamFrom,
    ) -> Result<(PendingGroup, GroupSubscription), SubscribeGroupError> {
        let group_id = group_id.into();
        let topic = actor_to_topic(group_id);

        let (tx, rx) = self.group_stream_from_inner::<NoBody>(topic, from).await?;

        let egress_handle = self.egress.handle();

        // Trigger repair so that any missing operations can be incorporated into the group.
        //
        // Operations might have not yet been incorporated into the group if a critical error
        // occurred which interrupted a preceding repair attempt, or if operations effecting this
        // group arrived since the last subscription.
        self.repair_task.repair_all().await?;

        // Even if there is no group yet we allow the user to subscribe, this is required to
        // receive the group's messages. The returned handle can be awaited until the group is
        // known or we've joined.
        let inner = self.spaces_manager.group(group_id);

        Ok(pending_group_stream(
            inner,
            self.store.clone(),
            egress_handle,
            self.repair_task.clone(),
            tx,
            rx,
        ))
    }

    async fn group_stream_from_inner<M>(
        &self,
        topic: impl Into<Topic>,
        from: StreamFrom,
    ) -> Result<(StreamPublisher<M>, StreamSubscription<M>), CreateStreamError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        let topic = topic.into();

        let mut post_pipeline = ProcessorHooksList::new();
        post_pipeline.push(SyncAuthoriserHook::new(self.sync_block_list.clone()));
        post_pipeline.push(RepairHook::new(self.repair_task.clone()));

        self.stream_from_inner(topic, from, StreamType::Group, post_pipeline, None)
            .await
    }

    /// Create a new group.
    ///
    /// Returns a `Group` for accessing the group API and it's event stream.
    pub async fn create_group(
        &self,
        initial_members: &[(ActorId, AccessLevel)],
    ) -> Result<(Group, GroupSubscription), CreateGroupError> {
        let initial_members = to_initial_members(initial_members);

        let (inner, output) = self.spaces_manager.create_group(&initial_members).await?;
        let group_id = output.group_id;

        let topic = actor_to_topic(group_id);
        let (tx, rx) = self
            .group_stream_from_inner(topic, StreamFrom::Frontier)
            .await?;

        let egress_handle = self.egress.handle();

        // Send group operations to the space processor and await completion.
        let mut group_ids = vec![];
        for (actor_id, _) in initial_members {
            if is_group(&self.store, actor_id).await? {
                group_ids.push(actor_id);
            }
        }

        if !group_ids.is_empty() {
            self.repair_task
                .repair_group_with(group_id, &group_ids)
                .await?;
        }

        // TODO: persist group state and dispatch enriched event.
        let processed = egress_handle
            .dispatch(output.message.into_operation(), topic)
            .await;
        processed.await?;

        Ok(group_stream(
            inner,
            self.store.clone(),
            egress_handle,
            self.repair_task.clone(),
            tx,
            rx,
        ))
    }

    /// Subscribe to an existing space.
    ///
    /// Returns a `PendingSpace` handle and the space's event stream. The handle can be awaited
    /// until the space is joined, to then access the space API.
    pub async fn space<M>(
        &self,
        space_id: impl Into<SpaceId>,
    ) -> Result<(PendingSpace<M>, SpaceSubscription<M>), SubscribeSpaceError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        self.space_from(space_id, StreamFrom::Frontier).await
    }

    /// Subscribe to an existing space and stream events starting from a given point.
    pub async fn space_from<M>(
        &self,
        space_id: impl Into<SpaceId>,
        from: StreamFrom,
    ) -> Result<(PendingSpace<M>, SpaceSubscription<M>), SubscribeSpaceError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        let space_id = space_id.into();

        tx!(self.store, {
            // Associate the space topic with our own member / key bundle logs.
            self.store
                .associate_tx(&Topic::from(space_id), &self.id(), &member_log_id())
                .await?;
        });

        // Even if there is no space yet we allow the user to subscribe, this is required to
        // announce our key bundles and receive the control messages bringing us into the space. The
        // returned handle can be awaited until we've joined.
        let inner = self.spaces_manager.space(space_id);

        // Populate the connection authoriser block-list based on members who were removed from, and
        // not later re-admitted to, the space. This is empty if we're subscribing for the first time
        // and the space is not known yet.
        let removed = self.spaces_manager.removed_space_members(space_id).await?;
        for node in removed {
            self.sync_block_list
                .block_topic(node, space_id.into())
                .await;
        }

        let (tx, rx) = self.space_stream_from_inner(space_id, from).await?;

        let egress_handle = self.egress.handle();

        // Trigger repair so that any missing operations can be incorporated into the space.
        //
        // Operations might have not yet been incorporated into the space if a critical error
        // occurred which interrupted a preceding repair attempt, or if operations effecting this
        // space arrived since the last subscription.
        self.repair_task.repair_all().await?;

        Ok(pending_spaces_stream::<M>(
            inner,
            self.store.clone(),
            egress_handle,
            self.repair_task.clone(),
            tx,
            rx,
        ))
    }

    async fn space_stream_from_inner<M>(
        &self,
        topic: impl Into<Topic>,
        from: StreamFrom,
    ) -> Result<(StreamPublisher<M>, StreamSubscription<M>), CreateStreamError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        let topic = topic.into();

        let mut post_pipeline = ProcessorHooksList::new();
        post_pipeline.push(SyncAuthoriserHook::new(self.sync_block_list.clone()));
        post_pipeline.push(RepairHook::new(self.repair_task.clone()));

        self.stream_from_inner(topic, from, StreamType::Space, post_pipeline, None)
            .await
    }

    /// Create a new space.
    ///
    /// Returns a `Space` for accessing the space API and it's event stream.
    pub async fn create_space<M>(
        &self,
    ) -> Result<(Space<M>, SpaceSubscription<M>), CreateSpaceError>
    where
        M: Serialize + for<'a> Deserialize<'a> + Send + 'static,
    {
        // TODO: Derive space id from the hash of the first control message.
        let space_id = Topic::random().into();

        // Associate the space topic with our own member / key bundle log.
        tx!(&self.store, {
            self.store
                .associate_tx(&Topic::from(space_id), &self.id(), &member_log_id())
                .await
        })?;

        // Establish a topic stream using the space id as a topic.
        let (tx, rx) = self
            .space_stream_from_inner(space_id, StreamFrom::Frontier)
            .await?;

        // Create a space.
        //
        // We always create a space with only us as the initial members.
        //
        // NOTE: As we know the space is created with no members which are groups we don't need to
        // manually push any groups into the space here.
        let (inner, output) = self.spaces_manager.create_space(space_id, &[]).await?;

        let egress_handle = self.egress.handle();

        dispatch_spaces_events(&egress_handle, space_id, output.messages).await?;

        let (space, rx) = spaces_stream::<M>(
            inner,
            self.store.clone(),
            egress_handle,
            self.repair_task.clone(),
            tx,
            rx,
        );

        Ok((space, rx))
    }

    /// Returns the node identifier (public key).
    pub fn id(&self) -> NodeId {
        self.forge.verifying_key()
    }

    /// Returns the network identifier being used by the node.
    pub fn network_id(&self) -> NetworkId {
        self.network.network_id()
    }

    /// Returns our own member handle including our latest valid key bundle.
    ///
    /// The key bundle is automatically published and renewed by a background task.
    pub async fn me(&self) -> Result<Member, MemberError> {
        let inner = self
            .spaces_manager
            .me()
            .await?
            .into_valid()
            .ok_or(MemberError::KeyBundleUnavailable)?;
        Ok(Member { inner })
    }

    /// Inserts a bootstrap node into the local address book.
    ///
    /// Bootstrap nodes are used as a starting point for the random-walk discovery algorithm to
    /// find other nodes in the network, without the need for any centralised registry. Any node
    /// can serve as a bootstrap into the network. The URL of the relay used by the bootstrap node
    /// is required to assist with connectivity (via relaying of traffic and negotiation of
    /// hole-punching for direct connections).
    ///
    /// Multiple bootstrap nodes can be registered. Each iteration of the discovery algorithm
    /// begins by picking a random node from the set of known bootstrap nodes. It's recommended to
    /// register several bootstrap nodes, especially if they are not highly-available; this
    /// offers redunancy in the case that any of the bootstrap nodes go offline or are otherwise
    /// unavailable.
    ///
    /// Consult the documentation of the `p2panda-discovery` crate for further details concerning
    /// the discovery protocol.
    pub async fn insert_bootstrap(
        &self,
        node_id: NodeId,
        relay_url: RelayUrl,
    ) -> Result<(), NetworkError> {
        self.network.insert_bootstrap(node_id, relay_url).await
    }
}

#[cfg(any(test, feature = "test_utils"))]
impl Node {
    /// Returns a clone of the underlying store for this `Node`.
    // NOTE(adz): This feels like something we would like to have on the regular Node API as well,
    // I'll leave it here for now until we've made a decision.
    pub fn store(&self) -> SqliteStore {
        self.store.clone()
    }

    pub fn spaces_manager(&self) -> SpacesManager {
        self.spaces_manager.clone()
    }

    pub fn sync_block_list(&self) -> &SyncBlockList {
        &self.sync_block_list
    }
}

/// Message acknowledgement policy for eventually-consistent topic streams.
///
/// Every `StreamSubscription` instance is stateful and keeps track of already acknowledged
/// operations by persisting them in the local SQLite database. Specifying a policy defines how and
/// when events are acknowledged.
///
/// Operations which have not been acknowledged yet will be automatically re-played when this stream
/// is created again.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub enum AckPolicy {
    /// Each individual message must be acknowledged.
    Explicit,

    /// No manual acknowledgment needed, node assumes acknowledgment on delivery.
    #[default]
    Automatic,
}

#[derive(Clone, Default, Debug)]
pub(crate) struct Config {
    pub ack_policy: AckPolicy,
    pub network: NetworkConfig,
}

/// Error occurred when spawning network or store processes.
#[derive(Debug, Error)]
#[allow(clippy::large_enum_variant)] // TODO: Reduce size of spaces error types.
pub enum SpawnError {
    #[error(transparent)]
    Network(#[from] NetworkError),

    #[error(transparent)]
    Store(#[from] SqliteError),

    #[error(transparent)]
    SpacesManager(#[from] SpacesManagerError),
}

/// Errors which can occur when creating a stream.
#[derive(Debug, Error)]
pub enum CreateStreamError {
    /// Another stream is still active for this topic.
    ///
    /// The topic becomes available again once the publisher and subscription halves of that stream
    /// are dropped.
    ///
    /// It is not recommended to create more than one subscription over the same topic as the acked
    /// state will be shared across them, leading to potentially surprising behaviour, such as "work
    /// stealing" processing behaviour across streams and potentially more duplicate events.
    #[error("another stream is already active for topic {0}")]
    AlreadySubscribed(Topic),

    /// Internal failure, for example a broken channel or networking setup issue.
    #[error("error occurred while creating stream: {0}")]
    Internal(String),
}

/// Errors which can occur when subscribing to a stream.
#[derive(Debug, Error)]
pub enum SubscribeSpaceError {
    #[error(transparent)]
    Manager(#[from] SpacesManagerError),

    #[error(transparent)]
    CreateStream(#[from] CreateStreamError),

    #[error(transparent)]
    Store(#[from] SqliteError),

    #[error(transparent)]
    ImportKeyBundle(#[from] ImportError),

    #[error(transparent)]
    Repair(#[from] RepairCommandError),
}

/// Errors which can occur when creating a space.
#[derive(Debug, Error)]
#[allow(clippy::large_enum_variant)] // TODO: Reduce size of spaces error types.
pub enum CreateSpaceError {
    #[error(transparent)]
    Manager(#[from] SpacesManagerError),

    #[error(transparent)]
    CreateStream(#[from] CreateStreamError),

    #[error(transparent)]
    Store(#[from] SqliteError),

    #[error(transparent)]
    Dispatch(#[from] DispatchError),

    #[error(transparent)]
    ImportKeyBundle(#[from] ImportError),
}

/// Errors which can occur when subscribing to a stream.
#[derive(Debug, Error)]
#[allow(clippy::large_enum_variant)] // TODO: Reduce size of spaces error types.
pub enum SubscribeGroupError {
    #[error(transparent)]
    Manager(#[from] SpacesManagerError),

    #[error(transparent)]
    CreateStream(#[from] CreateStreamError),

    #[error(transparent)]
    Store(#[from] SqliteError),

    #[error(transparent)]
    Repair(#[from] RepairCommandError),
}

/// Errors which can occur when creating a group.
#[derive(Debug, Error)]
#[allow(clippy::large_enum_variant)] // TODO: Reduce size of spaces error types.
pub enum CreateGroupError {
    #[error(transparent)]
    Manager(#[from] SpacesManagerError),

    #[error(transparent)]
    CreateStream(#[from] CreateStreamError),

    #[error(transparent)]
    Store(#[from] SqliteError),

    #[error(transparent)]
    Dispatch(#[from] DispatchError),

    #[error(transparent)]
    Repair(#[from] RepairCommandError),
}
