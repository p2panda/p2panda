// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::Duration;

use p2panda_core::Topic;
use p2panda_core::test_utils::setup_logging;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::NodeId;
use crate::discovery::{DiscoveryConfig, DiscoveryEvent, SessionRole};
use crate::test_utils::{TestNode, test_args_from_seed};

async fn session_ended_handle(node: &TestNode) -> JoinHandle<()> {
    let mut events = node.discovery.events().await.unwrap();

    tokio::spawn(async move {
        loop {
            let event = events.recv().await.unwrap();
            if let DiscoveryEvent::SessionEnded {
                role: SessionRole::Initiated,
                ..
            } = event
            {
                break;
            }
        }
    })
}

#[tokio::test]
async fn smoke_test() {
    setup_logging();

    // Spawn nodes.
    //
    // Bob's address book is empty.
    let mut bob = TestNode::spawn([8; 32], None).await;
    // Alice manually inserts Bob's info into her address book.
    let alice = TestNode::spawn([7; 32], Some(bob.node_info())).await;

    // Wait until both parties finished at least one discovery session.
    let alice_session_ended = session_ended_handle(&alice).await;
    let bob_session_ended = session_ended_handle(&bob).await;
    alice_session_ended.await.unwrap();
    bob_session_ended.await.unwrap();

    // Alice didn't learn about new transport info for Bob; the node info she
    // added manually was already the "latest".
    let alice_metrics = alice.discovery.metrics().await.unwrap();
    assert_eq!(alice_metrics.newly_learned_transport_infos, 0);

    // Bob learned of Alice.
    let bob_metrics = bob.discovery.metrics().await.unwrap();
    assert_eq!(bob_metrics.newly_learned_transport_infos, 1);

    // Alice should now be in the address book of Bob.
    let result = bob.address_book.node_info(alice.node_id()).await.unwrap();
    assert!(result.is_some());
}

/// A node whose discovery runs no random walkers, so it starts no discovery session on its own.
async fn without_walkers(seed: [u8; 32]) -> TestNode {
    let mut args = test_args_from_seed(seed);
    args.discovery_config = DiscoveryConfig {
        random_walkers_count: 0,
        ..DiscoveryConfig::default()
    };
    TestNode::spawn_with_args(args, None).await
}

/// Wait until the node's address book lists the other node as interested in the topic.
async fn learns_interest(node: &TestNode, other: NodeId, topic: Topic) {
    let mut interested = node.address_book.watch_topic(topic, false).await.unwrap();
    while let Some(update) = interested.recv().await {
        if update.value.contains(&other) {
            return;
        }
    }
}

#[tokio::test]
async fn subscribing_to_a_topic_checks_in_with_known_nodes() {
    setup_logging();

    // Alice and Bob know each other's addresses, as after an earlier discovery session or a
    // shared topic, but neither runs random walkers.
    let mut alice = without_walkers([20; 32]).await;
    let mut bob = without_walkers([21; 32]).await;
    alice
        .address_book
        .insert_node_info(bob.node_info())
        .await
        .unwrap();
    bob.address_book
        .insert_node_info(alice.node_info())
        .await
        .unwrap();

    // Alice is interested in a topic, then Bob subscribes to it too.
    let topic: Topic = [1; 32].into();
    alice
        .address_book
        .add_topic(alice.node_id(), topic)
        .await
        .unwrap();
    bob.address_book
        .add_topic(bob.node_id(), topic)
        .await
        .unwrap();

    // Bob compares his new topic with Alice at once, and both learn they share it.
    let wait = Duration::from_secs(5);
    timeout(wait, learns_interest(&bob, alice.node_id(), topic))
        .await
        .expect("bob learns alice is interested in the topic");
    timeout(wait, learns_interest(&alice, bob.node_id(), topic))
        .await
        .expect("alice learns bob is interested in the topic");
}
