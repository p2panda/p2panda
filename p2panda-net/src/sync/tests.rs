// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use p2panda_core::test_utils::setup_logging;
use p2panda_core::traits::Digest;
use p2panda_core::{Hash, Topic};
use p2panda_sync::traits::Protocol;
use p2panda_sync::{FromSync, ToSync};
use ractor::thread_local::{ThreadLocalActor, ThreadLocalActorSpawner};
use ractor::{ActorRef, call};
use rand::random;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::NodeId;
use crate::address_book::AddressBook;
use crate::addrs::NodeInfo;
use crate::gossip::Gossip;
use crate::iroh_endpoint::Endpoint;
use crate::sync::actors::{SyncManager, ToSyncManager, ToTopicManager, gossip_topic};
use crate::sync::authoriser::SyncBlockList;
use crate::sync::handle::{SyncHandle, SyncHandleError};
use crate::sync::hooks::SyncHooksList;
use crate::sync::session::{SessionBuilder, SyncSessionItem};
use crate::test_utils::{ApplicationArguments, test_args_from_seed};

const TEST_PROTOCOL_ID: [u8; 32] = [101; 32];

struct FailingNode {
    args: ApplicationArguments,
    address_book: AddressBook,
    sync_ref: ActorRef<ToSyncManager<DummySyncMessage, DummySyncEvent>>,
}

impl FailingNode {
    pub async fn spawn(
        seed: [u8; 32],
        node_infos: Vec<NodeInfo>,
        session_builder: FailingSessionBuilder,
    ) -> Self {
        let args = test_args_from_seed(seed);

        let address_book = AddressBook::builder().spawn().await.unwrap();

        // Pre-populate the address book with known addresses.
        for info in node_infos {
            address_book.insert_node_info(info).await.unwrap();
        }

        let endpoint = Endpoint::builder(address_book.clone())
            .config(args.iroh_config.clone())
            .signing_key(args.signing_key.clone())
            .spawn()
            .await
            .unwrap();

        let gossip = Gossip::builder(address_book.clone(), endpoint.clone())
            .spawn()
            .await
            .unwrap();

        let thread_pool = ThreadLocalActorSpawner::new();

        let mut hooks = SyncHooksList::new();
        hooks.push(SyncBlockList::default());

        let (sync_ref, _) = SyncManager::<FailingSessionBuilder>::spawn(
            None,
            (
                TEST_PROTOCOL_ID.to_vec(),
                session_builder,
                endpoint,
                gossip,
                hooks,
            ),
            thread_pool,
        )
        .await
        .unwrap();

        Self {
            args,
            address_book,
            sync_ref,
        }
    }

    pub fn node_id(&self) -> NodeId {
        self.args.verifying_key
    }

    pub fn shutdown(&self) {
        self.sync_ref.stop(None);
    }
}

#[derive(Debug, Error)]
enum SyncError {
    #[error("unexpected sync failure")]
    UnexpectedFailure,
}

#[derive(Debug, Clone)]
enum SyncBehaviour {
    Panic,
    Error,
    Wait,
}

#[derive(Debug)]
struct FailingSyncProtocol {
    behaviour: SyncBehaviour,
    _events: mpsc::Sender<DummySyncEvent>,
}

impl Protocol for FailingSyncProtocol {
    type Output = ();
    type Error = SyncError;
    type Message = ();

    async fn run(
        self,
        sink: &mut (impl Sink<Self::Message, Error = impl std::fmt::Debug> + Unpin),
        stream: &mut (impl Stream<Item = Result<Self::Message, impl std::fmt::Debug>> + Unpin),
    ) -> Result<Self::Output, Self::Error> {
        // Send one message otherwise the accepting peer will not be able to accept the connection.
        let _ = sink.send(()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        match self.behaviour {
            SyncBehaviour::Panic => panic!(),
            SyncBehaviour::Error => Err(SyncError::UnexpectedFailure),
            SyncBehaviour::Wait => {
                while stream.next().await.is_some() {}
                Err(SyncError::UnexpectedFailure)
            }
        }
    }
}

#[derive(Clone, Debug)]
struct FailingSessionBuilder {
    pub behaviour: SyncBehaviour,
}

impl FailingSessionBuilder {
    pub fn new(behaviour: SyncBehaviour) -> Self {
        Self { behaviour }
    }
}

#[derive(Clone, Debug)]
#[allow(unused)]
enum DummySyncEvent {
    SessionCreated,
    SyncStarted,
    Received(DummySyncMessage),
    SyncFinished,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum DummySyncMessage {
    Data,
    Close,
}

impl Digest<Hash> for DummySyncMessage {
    fn hash(&self) -> Hash {
        Hash::digest(format!("{self:?}"))
    }
}

impl SessionBuilder for FailingSessionBuilder {
    type Protocol = FailingSyncProtocol;
    type Operation = DummySyncMessage;
    type Event = DummySyncEvent;

    fn build(
        &self,
        _topic: Topic,
        _live_rx: Option<mpsc::Receiver<ToSync<Self::Operation>>>,
        events: mpsc::Sender<Self::Event>,
    ) -> Self::Protocol {
        events.try_send(DummySyncEvent::SessionCreated).unwrap();
        FailingSyncProtocol {
            behaviour: self.behaviour.clone(),
            _events: events,
        }
    }
}

impl SyncSessionItem<DummySyncMessage> for DummySyncEvent {
    fn operation(&self) -> Option<&DummySyncMessage> {
        match self {
            DummySyncEvent::Received(message) => Some(message),
            _ => None,
        }
    }
}

#[tokio::test]
async fn failed_sync_session_retry() {
    setup_logging();

    let topic = [0; 32].into();

    for (alice_behavior, bob_behavior) in [
        (SyncBehaviour::Panic, SyncBehaviour::Wait),
        (SyncBehaviour::Wait, SyncBehaviour::Panic),
        (SyncBehaviour::Error, SyncBehaviour::Wait),
        (SyncBehaviour::Wait, SyncBehaviour::Error),
        (SyncBehaviour::Error, SyncBehaviour::Error),
    ] {
        // Spawn nodes.
        let bob_sync_config = FailingSessionBuilder::new(bob_behavior);
        let mut bob = FailingNode::spawn(random(), vec![], bob_sync_config).await;

        let alice_sync_config = FailingSessionBuilder::new(alice_behavior);
        let alice =
            FailingNode::spawn(random(), vec![bob.args.node_info()], alice_sync_config).await;

        // Alice and Bob create stream for the same topic.
        let alice_handle = {
            let manager_ref = call!(alice.sync_ref, ToSyncManager::Create, topic, true).unwrap();
            SyncHandle::new(topic, alice.sync_ref.clone(), manager_ref)
        };
        let mut alice_subscription = alice_handle.subscribe().await.unwrap();

        let _bob_handle = {
            let manager_ref = call!(bob.sync_ref, ToSyncManager::Create, topic, true).unwrap();
            SyncHandle::new(topic, bob.sync_ref.clone(), manager_ref)
        };

        // Alice manually initiates a sync session with Bob.
        alice_handle.initiate_session(bob.node_id());

        let event = alice_subscription.next().await.unwrap();
        let expected_remote = bob.node_id();
        assert!(
            matches!(
                event,
                Ok(FromSync {
                    session_id: 0,
                    remote,
                    event: DummySyncEvent::SessionCreated
                }) if remote == expected_remote
            ),
            "{:#?}",
            event
        );
        let event = alice_subscription.next().await.unwrap();
        assert!(
            matches!(
                event,
                Ok(FromSync {
                    session_id: 1,
                    remote,
                    event: DummySyncEvent::SessionCreated
                }) if remote == expected_remote
            ),
            "{:#?}",
            event
        );

        alice.shutdown();
        bob.shutdown();
    }
}

#[tokio::test]
async fn shutdown_handles() {
    setup_logging();

    let topic = [1; 32].into();
    let node = FailingNode::spawn(
        random(),
        vec![],
        FailingSessionBuilder::new(SyncBehaviour::Wait),
    )
    .await;

    let handle_1 = {
        let manager_ref = call!(node.sync_ref, ToSyncManager::Create, topic, true).unwrap();
        SyncHandle::new(topic, node.sync_ref.clone(), manager_ref)
    };
    let handle_2 = {
        let manager_ref = call!(node.sync_ref, ToSyncManager::Create, topic, true).unwrap();
        SyncHandle::new(topic, node.sync_ref.clone(), manager_ref)
    };

    drop(handle_1);
    assert!(handle_2.subscribe().await.is_ok());

    // Closing one handle doesn't affect the others.
    let handle_3 = {
        let manager_ref = call!(node.sync_ref, ToSyncManager::Create, topic, true).unwrap();
        SyncHandle::new(topic, node.sync_ref.clone(), manager_ref)
    };
    handle_2.close().await.unwrap();
    assert!(handle_3.subscribe().await.is_ok());

    // Closed handles can't be used anymore.
    assert!(matches!(
        handle_2.subscribe().await,
        Err(SyncHandleError::Closed)
    ));
    assert!(matches!(
        handle_2.publish(DummySyncMessage::Data),
        Err(SyncHandleError::Closed)
    ));

    // Closing the last handle closes the topic.
    handle_3.close().await.unwrap();
    assert!(handle_3.subscribe().await.is_err());

    // Stale handles don't attach to a new topic manager for the same topic.
    let _handle_4 = {
        let manager_ref = call!(node.sync_ref, ToSyncManager::Create, topic, true).unwrap();
        SyncHandle::new(topic, node.sync_ref.clone(), manager_ref)
    };
    assert!(handle_3.subscribe().await.is_err());

    node.shutdown();
}

#[tokio::test]
async fn subscriptions_start_from_now() {
    setup_logging();

    let topic = [2; 32].into();
    let node = FailingNode::spawn(
        random(),
        vec![],
        FailingSessionBuilder::new(SyncBehaviour::Wait),
    )
    .await;

    let manager_ref = call!(node.sync_ref, ToSyncManager::Create, topic, true).unwrap();
    let handle = SyncHandle::new(topic, node.sync_ref.clone(), manager_ref.clone());

    // The first subscription receives events buffered since the topic was created.
    manager_ref
        .send_message(ToTopicManager::SessionItem(FromSync {
            session_id: 1,
            remote: node.node_id(),
            event: DummySyncEvent::SyncStarted,
        }))
        .unwrap();
    let mut subscription_1 = handle.subscribe().await.unwrap();
    assert_eq!(subscription_1.next().await.unwrap().unwrap().session_id, 1);

    manager_ref
        .send_message(ToTopicManager::SessionItem(FromSync {
            session_id: 2,
            remote: node.node_id(),
            event: DummySyncEvent::SyncStarted,
        }))
        .unwrap();
    assert_eq!(subscription_1.next().await.unwrap().unwrap().session_id, 2);

    // Later subscriptions only receive events from the point they subscribed.
    let mut subscription_2 = handle.subscribe().await.unwrap();
    manager_ref
        .send_message(ToTopicManager::SessionItem(FromSync {
            session_id: 3,
            remote: node.node_id(),
            event: DummySyncEvent::SyncStarted,
        }))
        .unwrap();
    assert_eq!(subscription_1.next().await.unwrap().unwrap().session_id, 3);
    assert_eq!(subscription_2.next().await.unwrap().unwrap().session_id, 3);

    node.shutdown();
}

#[tokio::test]
async fn no_duplicate_sessions_across_topics() {
    setup_logging();

    let topics: [Topic; 3] = [[3; 32].into(), [4; 32].into(), [5; 32].into()];

    // Alice and Bob know each other's addresses and that both hold all three topics. Alice also
    // knows Carol's address, but not her topics, so she only syncs with Carol when told to.
    let mut bob = FailingNode::spawn(
        random(),
        vec![],
        FailingSessionBuilder::new(SyncBehaviour::Wait),
    )
    .await;
    let mut carol = FailingNode::spawn(
        random(),
        vec![],
        FailingSessionBuilder::new(SyncBehaviour::Wait),
    )
    .await;
    let mut alice = FailingNode::spawn(
        random(),
        vec![bob.args.node_info(), carol.args.node_info()],
        FailingSessionBuilder::new(SyncBehaviour::Wait),
    )
    .await;
    bob.address_book
        .insert_node_info(alice.args.node_info())
        .await
        .unwrap();
    for (node, other) in [(&alice, &bob), (&bob, &alice)] {
        node.address_book
            .set_topics(other.node_id(), topics.map(gossip_topic))
            .await
            .unwrap();
    }

    // All three nodes sync all three topics; Alice watches the first.
    let mut handles = Vec::new();
    for node in [&alice, &bob, &carol] {
        for topic in topics {
            let manager_ref = call!(node.sync_ref, ToSyncManager::Create, topic, true).unwrap();
            handles.push(SyncHandle::new(topic, node.sync_ref.clone(), manager_ref));
        }
    }
    let mut first_topic = handles[0].subscribe().await.unwrap();

    // Alice and Bob each initiate one session with the other over the first topic.
    for _ in 0..2 {
        let session = first_topic.next().await.unwrap().unwrap();
        assert_eq!(session.remote, bob.node_id());
    }

    // Session ids count up per topic, so the id of Alice's next session, with Carol, tells how many
    // she started before it: two, not one per topic each node holds.
    handles[0].initiate_session(carol.node_id());
    let session_with_carol = loop {
        let session = first_topic.next().await.unwrap().unwrap();
        if session.remote == carol.node_id() {
            break session;
        }
    };
    assert_eq!(session_with_carol.session_id, 2);

    alice.shutdown();
    bob.shutdown();
    carol.shutdown();
}
