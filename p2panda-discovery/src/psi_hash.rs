// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{BTreeMap, HashSet};
use std::fmt::Debug;
use std::io::Write;
use std::marker::PhantomData;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use p2panda_core::Topic;
use p2panda_core::rng::Rng;
use p2panda_store::address_book::{AddressBookStore, NodeInfo};
use rand::CryptoRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::traits::{DiscoveryProtocol, DiscoveryResult, LocalTopics};

const ALICE_SALT_BYTE: u8 = 0;
const BOB_SALT_BYTE: u8 = 1;

/// PSI protocol message.
///
/// Alice (the initiator) and Bob (the accepter) exchange these messages in the order they are
/// written here. Any out of order message recieved should result in the protocol returning an
/// error.
#[derive(Serialize, Deserialize)]
pub enum PsiHashMessage<ID, N>
where
    N: NodeInfo<ID>,
    for<'a> N::Transports: Serialize + Deserialize<'a>,
    ID: Ord,
{
    /// Alice initiates, sending bob her 32 bytes of randomness for half of the salt.
    AliceSaltHalf { alice_salt_half: [u8; 32] },

    /// Bob sends back his half of the salt, along with his topics hashed using the combined salt.
    BobSaltHalfAndHashedData {
        bob_salt_half: [u8; 32],
        topics_for_alice: HashSet<Topic>,
    },

    /// Alice replies with her own hashed topics.
    AliceHashedData { topics_for_bob: HashSet<Topic> },

    /// Both peers then also exchange a list of other nodes they are aware of for peer discovery.
    Nodes {
        transport_infos: BTreeMap<ID, N::Transports>,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// If enabled the protocol will only share transport infos of nodes which have at least one
    /// common topic with the remote node.
    pub share_nodes_with_common_topics: bool,
}

/// Private set intersection (PSI) protocol for topic discovery.
///
/// PSI is a method for determining commonly held information between parties without revealing the
/// actual values. Here this is done by exchanging hashed versions of the topics so that each peer
/// can compute the intersection locally. At the end of a sucessful run both peers should end up
/// with the same set of intersecting topics.
///
/// We generate a salt that is unique per session by concatenating random bytes from both peers and
/// use it in the hash to prevent replay attacks. Additionally we add a single constant byte to the
/// salt depending on which peer the message is coming from so that bob cannot simply replay
/// alice's hashes as their own answer.
pub struct PsiHashDiscoveryProtocol<S, P, ID, N> {
    store: S,
    subscription: P,
    rng: Rng,
    my_node_id: ID,
    remote_node_id: ID,
    config: Config,
    _marker: PhantomData<N>,
}

impl<S, P, ID, N> PsiHashDiscoveryProtocol<S, P, ID, N> {
    pub fn new<R: CryptoRng + ?Sized>(
        store: S,
        subscription: P,
        rng: &mut R,
        my_node_id: ID,
        remote_node_id: ID,
    ) -> Self {
        Self::with_config(
            store,
            subscription,
            rng,
            my_node_id,
            remote_node_id,
            Config::default(),
        )
    }

    pub fn with_config<R: CryptoRng + ?Sized>(
        store: S,
        subscription: P,
        rng: &mut R,
        my_node_id: ID,
        remote_node_id: ID,
        config: Config,
    ) -> Self {
        let rng = Rng::from_rng(rng);

        Self {
            store,
            subscription,
            rng,
            my_node_id,
            remote_node_id,
            config,
            _marker: PhantomData,
        }
    }

    /// Gather transport infos of nodes interested in common topics and always include our own.
    ///
    /// We don't share any node infos outside of this scope for privacy reasons.
    async fn gather_transport_infos(
        &self,
        topics: Vec<Topic>,
    ) -> Result<BTreeMap<ID, N::Transports>, PsiHashError<S, P, ID, N>>
    where
        S: AddressBookStore<ID, N>,
        P: LocalTopics,
        ID: PartialEq + Ord,
        N: NodeInfo<ID>,
    {
        let node_infos = if self.config.share_nodes_with_common_topics {
            let mut result = self
                .store
                .node_infos_by_topics(&topics)
                .await
                .map_err(PsiHashError::Store)?;

            // Always include our own transport info (in case it changed).
            let contains_our_info = result.iter().any(|info| info.id() == self.my_node_id);
            if !contains_our_info
                && let Some(my_node_info) = self
                    .store
                    .node_info(&self.my_node_id)
                    .await
                    .map_err(PsiHashError::Store)?
            {
                result.extend([my_node_info]);
            }

            result
        } else {
            self.store
                .all_node_infos()
                .await
                .map_err(PsiHashError::Store)?
        };

        // Assemble transport info results.
        let mut map = BTreeMap::new();
        for node_info in node_infos {
            if let Some(transport_info) = node_info.transports() {
                map.insert(node_info.id(), transport_info);
            }
        }
        Ok(map)
    }
}

impl<S, P, ID, N> DiscoveryProtocol<ID, N> for PsiHashDiscoveryProtocol<S, P, ID, N>
where
    S: AddressBookStore<ID, N>,
    P: LocalTopics,
    ID: Clone + Ord,
    N: NodeInfo<ID>,
    for<'a> N::Transports: Serialize + Deserialize<'a>,
{
    type Error = PsiHashError<S, P, ID, N>;

    type Message = PsiHashMessage<ID, N>;

    async fn alice(
        &self,
        tx: &mut (impl Sink<Self::Message, Error = impl Debug> + Unpin),
        rx: &mut (impl Stream<Item = Result<Self::Message, impl Debug>> + Unpin),
    ) -> Result<DiscoveryResult<ID, N>, Self::Error> {
        let alice_salt_half = self.rng.random_array();

        let message_1 = PsiHashMessage::AliceSaltHalf { alice_salt_half };
        tx.send(message_1).await.map_err(|_| PsiHashError::Sink)?;

        let message_2 = match rx.next().await {
            Some(val) => val.map_err(|_| PsiHashError::Stream)?,
            None => {
                return Err(PsiHashError::Stream);
            }
        };

        let PsiHashMessage::BobSaltHalfAndHashedData {
            bob_salt_half,
            topics_for_alice,
        } = message_2
        else {
            return Err(PsiHashError::UnexpectedMessage);
        };

        let my_topics: Vec<Topic> = self
            .subscription
            .topics()
            .await
            .map_err(PsiHashError::Subscription)?
            .into_iter()
            .collect();

        // Final salts.
        let alice_final_salt = combine_salt(&alice_salt_half, &bob_salt_half, &ALICE_SALT_BYTE);
        let bob_final_salt = combine_salt(&alice_salt_half, &bob_salt_half, &BOB_SALT_BYTE);

        // Alice computes intersection of their own work with what Bob sent them.
        let topics_intersection =
            compute_intersection(&my_topics, &topics_for_alice, &bob_final_salt)?;

        // Alice needs to hash their data with their salt and send to Bob so they can do the same.
        let topics_for_bob: HashSet<Topic> =
            HashSet::from_iter(hash_vector(&my_topics, &alice_final_salt)?);

        tx.send(PsiHashMessage::AliceHashedData { topics_for_bob })
            .await
            .map_err(|_| PsiHashError::Sink)?;

        let message_4 = match rx.next().await {
            Some(val) => val.map_err(|_| PsiHashError::Stream)?,
            None => {
                return Err(PsiHashError::Stream);
            }
        };

        let PsiHashMessage::Nodes { transport_infos } = message_4 else {
            return Err(PsiHashError::UnexpectedMessage);
        };

        tx.send(PsiHashMessage::Nodes {
            transport_infos: self
                .gather_transport_infos(topics_intersection.clone().into_iter().collect::<Vec<_>>())
                .await?,
        })
        .await
        .map_err(|_| PsiHashError::Sink)?;

        Ok(DiscoveryResult {
            remote_node_id: self.remote_node_id.clone(),
            transport_infos,
            topics: topics_intersection,
        })
    }

    async fn bob(
        &self,
        tx: &mut (impl Sink<Self::Message, Error = impl Debug> + Unpin),
        rx: &mut (impl Stream<Item = Result<Self::Message, impl Debug>> + Unpin),
    ) -> Result<DiscoveryResult<ID, N>, Self::Error> {
        let Some(Ok(message_1)) = rx.next().await else {
            return Err(PsiHashError::Stream);
        };

        let PsiHashMessage::AliceSaltHalf { alice_salt_half } = message_1 else {
            return Err(PsiHashError::UnexpectedMessage);
        };
        let bob_salt_half = self.rng.random_array();

        let alice_final_salt = combine_salt(&alice_salt_half, &bob_salt_half, &ALICE_SALT_BYTE);
        let bob_final_salt = combine_salt(&alice_salt_half, &bob_salt_half, &BOB_SALT_BYTE);

        let my_topics: Vec<Topic> = self
            .subscription
            .topics()
            .await
            .map_err(PsiHashError::Subscription)?
            .into_iter()
            .collect();

        let topics_for_alice: HashSet<Topic> =
            HashSet::from_iter(hash_vector(&my_topics, &bob_final_salt)?);

        tx.send(PsiHashMessage::BobSaltHalfAndHashedData {
            bob_salt_half,
            topics_for_alice,
        })
        .await
        .map_err(|_| PsiHashError::Sink)?;

        let Some(Ok(message_3)) = rx.next().await else {
            return Err(PsiHashError::Stream);
        };

        let PsiHashMessage::AliceHashedData { topics_for_bob } = message_3 else {
            return Err(PsiHashError::UnexpectedMessage);
        };

        let topics_intersection =
            compute_intersection(&my_topics, &topics_for_bob, &alice_final_salt)?;

        tx.send(PsiHashMessage::Nodes {
            transport_infos: self
                .gather_transport_infos(topics_intersection.clone().into_iter().collect::<Vec<_>>())
                .await?,
        })
        .await
        .map_err(|_| PsiHashError::Sink)?;

        let Some(Ok(message_5)) = rx.next().await else {
            return Err(PsiHashError::Stream);
        };

        let PsiHashMessage::Nodes { transport_infos } = message_5 else {
            return Err(PsiHashError::UnexpectedMessage);
        };

        Ok(DiscoveryResult {
            remote_node_id: self.remote_node_id.clone(),
            transport_infos,
            topics: topics_intersection,
        })
    }
}

/// Compute intersection between our vector of topics and a hashed set from the peer as a set.
fn compute_intersection(
    local_topics: &[Topic],
    remote_hashes: &HashSet<Topic>,
    salt: &[u8; 65],
) -> Result<HashSet<Topic>, std::io::Error> {
    let local_topics_hashed = hash_vector(local_topics, salt)?;
    let mut intersection: HashSet<Topic> = HashSet::new();
    for (i, local_hash) in local_topics_hashed.iter().enumerate() {
        if remote_hashes.contains(local_hash) {
            intersection.insert(local_topics[i]);
        }
    }
    Ok(intersection)
}

/// Hash a vector of topics.
fn hash_vector(topics: &[Topic], salt: &[u8; 65]) -> Result<Vec<Topic>, std::io::Error> {
    topics
        .iter()
        .map(|topic| hash(topic.as_bytes(), salt))
        .map(|result| match result {
            Ok(topic) => Ok(topic.into()),
            Err(err) => Err(err),
        })
        .collect()
}

/// Hash a topic with a salt using blake3.
fn hash(data: &[u8; 32], salt: &[u8; 65]) -> Result<[u8; 32], std::io::Error> {
    let mut hash = blake3::Hasher::new();
    hash.write_all(data)?;
    hash.write_all(salt)?;
    Ok(*hash.finalize().as_bytes())
}

/// Concatenates the two salt halves generated by each peer into a single salt unique for this
/// session.
///
/// We use [ALICE_SALT_BYTE] or [BOB_SALT_BYTE] to make the hashing unique in both directions. If
/// alice and bob used the exact same salt bob could fool alice by simply replaying alices hashes
/// back to her.
fn combine_salt(alice_salt_half: &[u8; 32], bob_salt_half: &[u8; 32], pair_byte: &u8) -> [u8; 65] {
    let mut output: [u8; 65] = [0; 65];
    output[0..32].copy_from_slice(alice_salt_half);
    output[32..64].copy_from_slice(bob_salt_half);
    output[64] = *pair_byte;
    output
}

#[derive(Debug, Error)]
pub enum PsiHashError<S, P, ID, N>
where
    S: AddressBookStore<ID, N>,
    P: LocalTopics,
    N: NodeInfo<ID>,
{
    /// Error reading from the address book store.
    #[error("{0}")]
    Store(S::Error),

    /// Error reading topics from the provided subscription.
    #[error("{0}")]
    Subscription(P::Error),

    /// Peer sent us a message out of order.
    #[error("received unexpected message")]
    UnexpectedMessage,

    /// Cannot read from stream, connection is closed.
    #[error("stream closed unexpectedly")]
    Stream,

    /// Cannot write into stream, connection is closed.
    #[error("sink closed unexpectedly")]
    Sink,

    /// Hash error from BLAKE3 library.
    #[error(transparent)]
    Hash(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use futures_channel::mpsc;
    use futures_util::{SinkExt, StreamExt};
    use p2panda_core::SigningKey;
    use p2panda_core::rng::Rng;
    use p2panda_store::address_book::AddressBookStore;
    use p2panda_store::address_book::test_utils::{TestNodeId, TestNodeInfo};
    use p2panda_store::{SqliteStore, tx_unwrap};

    use crate::test_utils::TestSubscription;
    use crate::traits::DiscoveryProtocol;

    use super::{Config, PsiHashDiscoveryProtocol, PsiHashError, PsiHashMessage};

    #[tokio::test]
    async fn topic_discovery() {
        let mut rng = Rng::from_seed([0; 32]);

        let alice = SigningKey::from_rng(&mut rng).verifying_key();
        let bob = SigningKey::from_rng(&mut rng).verifying_key();

        let mut alice_subscription = TestSubscription::default();
        alice_subscription.topics.insert([1; 32].into());
        alice_subscription.topics.insert([2; 32].into());
        alice_subscription.topics.insert([98; 32].into());
        alice_subscription.topics.insert([99; 32].into());
        let alice_store = SqliteStore::temporary().await;

        let mut bob_subscription = TestSubscription::default();
        bob_subscription.topics.insert([2; 32].into());
        bob_subscription.topics.insert([3; 32].into());
        bob_subscription.topics.insert([99; 32].into());
        bob_subscription.topics.insert([100; 32].into());
        let bob_store = SqliteStore::temporary().await;

        let alice_protocol = PsiHashDiscoveryProtocol::<_, _, _, TestNodeInfo>::new(
            alice_store,
            alice_subscription,
            &mut rng,
            alice,
            bob,
        );
        let bob_protocol = PsiHashDiscoveryProtocol::<_, _, _, TestNodeInfo>::new(
            bob_store,
            bob_subscription,
            &mut rng,
            bob,
            alice,
        );

        let (mut alice_tx, alice_rx) = mpsc::channel(16);
        let (mut bob_tx, bob_rx) = mpsc::channel(16);

        let bob_handle = tokio::task::spawn(async move {
            let mut alice_rx = alice_rx.map(Ok::<_, ()>);
            let Ok(result) = bob_protocol.bob(&mut bob_tx, &mut alice_rx).await else {
                panic!("running bob protocol failed");
            };
            result
        });

        // Wait until Alice has finished and store their results
        let mut bob_rx = bob_rx.map(Ok::<_, ()>);
        let Ok(alice_result) = alice_protocol.alice(&mut alice_tx, &mut bob_rx).await else {
            panic!("running alice protocol failed");
        };

        // Wait until Bob has finished and store their results.
        let bob_result = bob_handle.await.expect("local task failure");

        let expected = HashSet::from_iter([[2; 32].into(), [99; 32].into()]);
        assert_eq!(alice_result.topics, expected);
        assert_eq!(bob_result.topics, expected);
    }

    #[tokio::test]
    async fn topic_out_of_order_alice() {
        let mut rng = Rng::from_seed([0; 32]);

        let alice = SigningKey::from_rng(&mut rng).verifying_key();
        let bob = SigningKey::from_rng(&mut rng).verifying_key();

        let mut alice_subscription = TestSubscription::default();
        alice_subscription.topics.insert([1; 32].into());
        alice_subscription.topics.insert([99; 32].into());
        let alice_store = SqliteStore::temporary().await;

        let alice_protocol = PsiHashDiscoveryProtocol::<_, _, TestNodeId, TestNodeInfo>::new(
            alice_store,
            alice_subscription,
            &mut rng,
            alice,
            bob,
        );

        let (mut alice_tx, _alice_rx) = mpsc::channel(16);
        let (mut bob_tx, bob_rx) = mpsc::channel(16);

        let bob_handle = tokio::task::spawn(async move {
            let _result = bob_tx
                .send(PsiHashMessage::AliceSaltHalf {
                    alice_salt_half: [0; 32],
                })
                .await;
        });

        let mut bob_rx = bob_rx.map(Ok::<_, ()>);
        let alice_result = alice_protocol.alice(&mut alice_tx, &mut bob_rx).await;
        let _bob_result = bob_handle.await;
        std::assert_matches!(alice_result, Err(PsiHashError::UnexpectedMessage));
    }

    #[tokio::test]
    async fn topic_out_of_order_bob() {
        let mut rng = Rng::from_seed([0; 32]);

        let alice = SigningKey::from_rng(&mut rng).verifying_key();
        let bob = SigningKey::from_rng(&mut rng).verifying_key();

        let mut bob_subscription = TestSubscription::default();
        bob_subscription.topics.insert([1; 32].into());
        bob_subscription.topics.insert([99; 32].into());
        let bob_store = SqliteStore::temporary().await;

        let bob_protocol = PsiHashDiscoveryProtocol::<_, _, TestNodeId, TestNodeInfo>::new(
            bob_store,
            bob_subscription,
            &mut rng,
            alice,
            bob,
        );

        let (mut bob_tx, _) = mpsc::channel(16);
        let (mut alice_tx, alice_rx) = mpsc::channel(16);

        tokio::task::spawn(async move {
            let _result = alice_tx
                .send(PsiHashMessage::AliceHashedData {
                    topics_for_bob: HashSet::new(),
                })
                .await;
        });

        let mut alice_rx = alice_rx.map(Ok::<_, ()>);
        let bob_result = bob_protocol.bob(&mut bob_tx, &mut alice_rx).await;
        std::assert_matches!(bob_result, Err(PsiHashError::UnexpectedMessage));
    }

    #[tokio::test]
    async fn transport_info() {
        let mut rng = Rng::from_seed([0; 32]);

        let alice = SigningKey::from_rng(&mut rng).verifying_key();
        let bob = SigningKey::from_rng(&mut rng).verifying_key();
        let charlie = SigningKey::from_rng(&mut rng).verifying_key();
        let daphne = SigningKey::from_rng(&mut rng).verifying_key();

        // Alice, Bob and Charlie share the same topic [1; 32] while only Bob and Daphne share
        // topic [2; 32]. Alice should _not_ learn transport info about Daphne and only about
        // Charlie.
        //
        // 0: Alice:   [1; 32]
        // 1: Bob:     [1; 32] [2; 32]
        // 2: Charlie: [1; 32]
        // 3: Daphne:          [2; 32]

        // Prepare Alice.
        let mut alice_subscription = TestSubscription::default();
        alice_subscription.topics.insert([1; 32].into());

        let alice_store = SqliteStore::temporary().await;

        tx_unwrap!(alice_store, {
            alice_store
                .insert_node_info_tx(TestNodeInfo::new(alice).with_random_address(&mut rng))
                .await
                .unwrap();

            <SqliteStore as AddressBookStore<TestNodeId, TestNodeInfo>>::set_topics_tx(
                &alice_store,
                alice,
                HashSet::from_iter([[1; 32].into()]),
            )
            .await
            .unwrap();
        });

        // Prepare Bob.
        let mut bob_subscription = TestSubscription::default();
        bob_subscription.topics.insert([1; 32].into());
        bob_subscription.topics.insert([2; 32].into());

        let bob_store = SqliteStore::temporary().await;

        tx_unwrap!(bob_store, {
            bob_store
                .insert_node_info_tx(TestNodeInfo::new(bob).with_random_address(&mut rng))
                .await
                .unwrap();

            <SqliteStore as AddressBookStore<TestNodeId, TestNodeInfo>>::set_topics_tx(
                &bob_store,
                bob,
                HashSet::from_iter([[1; 32].into(), [2; 32].into()]),
            )
            .await
            .unwrap();
        });

        // "Charlie"
        tx_unwrap!(bob_store, {
            bob_store
                .insert_node_info_tx(TestNodeInfo::new(charlie).with_random_address(&mut rng))
                .await
                .unwrap();

            <SqliteStore as AddressBookStore<TestNodeId, TestNodeInfo>>::set_topics_tx(
                &bob_store,
                charlie,
                HashSet::from_iter([[1; 32].into()]),
            )
            .await
            .unwrap();
        });

        // "Daphne"
        tx_unwrap!(bob_store, {
            bob_store
                .insert_node_info_tx(TestNodeInfo::new(daphne).with_random_address(&mut rng))
                .await
                .unwrap();

            <SqliteStore as AddressBookStore<TestNodeId, TestNodeInfo>>::set_topics_tx(
                &bob_store,
                daphne,
                HashSet::from_iter([[2; 32].into()]),
            )
            .await
            .unwrap();
        });

        let config = Config {
            share_nodes_with_common_topics: true,
        };

        let alice_protocol =
            PsiHashDiscoveryProtocol::<_, _, TestNodeId, TestNodeInfo>::with_config(
                alice_store,
                alice_subscription,
                &mut rng,
                alice,
                bob,
                config.clone(),
            );
        let bob_protocol = PsiHashDiscoveryProtocol::with_config(
            bob_store,
            bob_subscription,
            &mut rng,
            bob,
            alice,
            config,
        );

        let (mut alice_tx, alice_rx) = mpsc::channel(16);
        let (mut bob_tx, bob_rx) = mpsc::channel(16);

        let bob_handle = tokio::task::spawn(async move {
            let mut alice_rx = alice_rx.map(Ok::<_, ()>);
            let Ok(result) = bob_protocol.bob(&mut bob_tx, &mut alice_rx).await else {
                panic!("running bob protocol failed");
            };
            result
        });

        let mut bob_rx = bob_rx.map(Ok::<_, ()>);
        let Ok(alice_result) = alice_protocol.alice(&mut alice_tx, &mut bob_rx).await else {
            panic!("running alice protocol failed");
        };

        // Wait until Bob has finished.
        let bob_result = bob_handle.await.expect("local task failure");

        // Alice learned about Charlie.
        assert!(alice_result.transport_infos.contains_key(&bob));
        assert!(alice_result.transport_infos.contains_key(&charlie));
        assert_eq!(alice_result.transport_infos.len(), 2);

        // Alice did _not_ learn about Daphne.
        assert!(!alice_result.transport_infos.contains_key(&daphne));

        // Bob only got the info of Alice.
        assert!(bob_result.transport_infos.contains_key(&alice));
        assert_eq!(bob_result.transport_infos.len(), 1);
    }
}
