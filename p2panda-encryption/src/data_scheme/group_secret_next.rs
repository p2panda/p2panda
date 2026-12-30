// SPDX-License-Identifier: MIT OR Apache-2.0

//! Methods to create and maintain multiple secrets known by a group which are used to encrypt and
//! decrypt data.
use std::collections::{HashMap, HashSet};
use std::hash::Hash as StdHash;
use std::marker::PhantomData;

use p2panda_core::cbor::{DecodeError, EncodeError};
use p2panda_core::rng::Rng;
use p2panda_core::{Author, OperationId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::crypto::Secret;
use crate::crypto::sha2::{SHA256_DIGEST_SIZE, sha2_256};

/// 256-bit secret group key.
pub const GROUP_SECRET_SIZE: usize = 32;

/// Public identifier for each secret. This is the SHA256 digest of the secret key itself.
///
/// Can be used to help the receiver of a ciphertext to understand which key they can use to decrypt
/// the message.
pub type GroupSecretId = [u8; SHA256_DIGEST_SIZE];

/// Symmetric group secret used to encrypt data.
///
/// Group secrets can be used multiple times and are dropped never or only manually by the application,
/// thus providing a weaker forward secrecy than p2panda's "message encryption" scheme.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSecret(Secret<GROUP_SECRET_SIZE>);

impl GroupSecret {
    /// Generates a new group secret from random number source and returns it.
    pub(crate) fn from_rng(rng: &Rng) -> Self {
        let bytes: [u8; GROUP_SECRET_SIZE] = rng.random_array();
        Self(Secret::from_bytes(bytes))
    }

    /// Returns identifier (SHA256 hash) for this secret.
    pub fn id(&self) -> GroupSecretId {
        sha2_256(&[self.0.as_bytes()])
    }

    /// Returns secret key as bytes.
    pub(crate) fn as_bytes(&self) -> &[u8; GROUP_SECRET_SIZE] {
        self.0.as_bytes()
    }
}

impl StdHash for GroupSecret {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id().hash(state);
    }
}

/// Information we hold locally for a group secret.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "test_utils"), derive(Clone))]
pub struct GroupSecretInfo<ID, OP>
where
    ID: Author,
    OP: OperationId,
{
    /// Group secret identifier.
    pub id: GroupSecretId,

    /// Secret AEAD key, if we hold it.
    ///
    /// Sometimes we only know that a group secret was introduced, but we don't know the secret
    /// itself, for example if we've removed ourselves from the group, in this case this value is `None`.
    pub secret: Option<GroupSecret>,

    /// Identifier of key agreement operation which introduced the secret.
    pub introduced_by: OP,

    /// Authors who know the secret.
    pub known_by: HashSet<ID>,
}

/// What a processed key agreement operation has seen.
///
/// Key agreement operations are causally ordered. If a group secret or an attenuation was published
/// _before_ it, then all of these previous "events" are recorded here in this "seen" table.
///
/// Secrets or attenuations are not "seen" by this key agreement operation if they've happened _at
/// the same time_ (concurrently) or _after_ it.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "test_utils"), derive(Clone))]
pub struct Seen<OP>
where
    OP: OperationId,
{
    /// Group secrets introduced by operation or before it.
    pub secrets: HashSet<GroupSecretId>,

    /// Attenuations named by operation or before it.
    pub attenuations: HashSet<OP>,
}

/// Bundle of all secrets used by a group to encrypt and decrypt it's data.
///
/// Peers manage all secrets they generated or learned about in this bundle. New secrets are added
/// to the bundle when a group got updated, a member was added or removed.
///
/// Secrets inside the bundle can be removed if the application considers them due, otherwise a
/// bundle will grow in size and no forward secrecy is given.
#[derive(Debug)]
pub struct SecretBundle<ID, OP> {
    _marker: PhantomData<(ID, OP)>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "test_utils"), derive(Clone))]
pub struct SecretBundleState<ID, OP>
where
    ID: Author,
    OP: OperationId,
{
    /// All known group secrets.
    secrets: HashMap<GroupSecretId, GroupSecretInfo<ID, OP>>,

    /// What every processed key agreement operation has seen.
    seen: HashMap<OP, Seen<OP>>,
}

impl<ID, OP> SecretBundleState<ID, OP>
where
    ID: Author,
    OP: OperationId,
{
    /// Returns all secrets, sorted by id.
    pub fn secrets(&self) -> Vec<GroupSecret> {
        let mut secrets: Vec<GroupSecret> = self
            .secrets
            .values()
            .filter_map(|info| info.secret.as_ref())
            .cloned()
            .collect();
        secrets.sort_by_key(|secret| secret.id());
        secrets
    }

    /// Returns the latest secret we hold which is not dead, to encrypt new data with.
    ///
    /// If `None` then we either don't know about any secrets yet or all currently known group
    /// secrets are dead. In this case a new group secret needs to be introduced via an UPDATE
    /// key agreement operation before publishing any new data.
    pub fn latest_secret(&self) -> Option<&GroupSecret> {
        let alive_secrets: Vec<&GroupSecretInfo<ID, OP>> = self
            .secrets
            .values()
            .filter(|info| info.secret.is_some() && !self.is_secret_dead(&info.id))
            .collect();

        alive_secrets
            .iter()
            // Look at the "heads".
            .filter(|info| {
                !alive_secrets
                    .iter()
                    .any(|other| self.is_secret_before(&info.id, &other.id))
            })
            // Concurrent secrets are tie-broken by the larger id.
            .max_by_key(|info| info.id)
            .and_then(|info| info.secret.as_ref())
    }

    /// Returns true if we know of an attenuation which the operation introducing this secret has
    /// not seen.
    pub fn is_secret_dead(&self, id: &GroupSecretId) -> bool {
        let Some(seen) = self.secret_seen_by(id) else {
            return true;
        };

        self.seen
            .values()
            .any(|other| !other.attenuations.is_subset(&seen.attenuations))
    }

    /// Returns true if the secret was introduced causally before the other one.
    pub fn is_secret_before(&self, id: &GroupSecretId, other: &GroupSecretId) -> bool {
        id != other
            && self
                .secret_seen_by(other)
                .is_some_and(|seen| seen.secrets.contains(id))
    }

    /// What the operation introducing this secret has seen.
    ///
    /// This method finds the key agreement operation which introduced the group secret with the
    /// given identifier and returns the `Seen` information.
    fn secret_seen_by(&self, id: &GroupSecretId) -> Option<&Seen<OP>> {
        self.secrets
            .get(id)
            .and_then(|info| self.seen.get(&info.introduced_by))
    }
}

impl<ID, OP> SecretBundle<ID, OP>
where
    ID: Author,
    OP: OperationId,
{
    /// Initialises empty secret bundle state.
    pub fn init() -> SecretBundleState<ID, OP> {
        SecretBundleState {
            secrets: HashMap::new(),
            seen: HashMap::new(),
        }
    }

    /// Records what an operation has seen: everything its dependencies have seen, plus the secret
    /// and attenuations it brings in itself.
    pub fn record_operation(
        mut y: SecretBundleState<ID, OP>,
        operation_id: OP,
        author: ID,
        dependencies: &[OP],
        group_secret_id: Option<GroupSecretId>,
        attenuation_ids: &[OP],
    ) -> SecretBundleState<ID, OP> {
        let mut seen = Seen {
            secrets: HashSet::from_iter(group_secret_id),
            attenuations: HashSet::from_iter(attenuation_ids.iter().copied()),
        };

        // Operations are processed in causal order, dependencies are always recorded already.
        for dependency in dependencies {
            if let Some(previous) = y.seen.get(dependency) {
                seen.secrets.extend(&previous.secrets);
                seen.attenuations.extend(&previous.attenuations);
            }
        }

        y.seen.insert(operation_id, seen);

        // We dont hold a newly introduced secret until we received or generated it.
        if let Some(id) = group_secret_id {
            y.secrets.entry(id).or_insert(GroupSecretInfo {
                id,
                secret: None,
                introduced_by: operation_id,
                known_by: HashSet::from([author]),
            });
        }

        y
    }

    /// Marks secrets as known by an author.
    pub fn add_known_by(
        mut y: SecretBundleState<ID, OP>,
        author: ID,
        ids: &[GroupSecretId],
    ) -> SecretBundleState<ID, OP> {
        for id in ids {
            if let Some(info) = y.secrets.get_mut(id) {
                info.known_by.insert(author);
            }
        }
        y
    }

    /// Inserts a secret we hold into the bundle.
    pub fn insert_secret(
        mut y: SecretBundleState<ID, OP>,
        secret: GroupSecret,
    ) -> SecretBundleState<ID, OP> {
        if let Some(info) = y.secrets.get_mut(&secret.id()) {
            info.secret = Some(secret);
        }
        y
    }
}

#[derive(Debug, Error)]
pub enum GroupSecretError {
    #[error("the given key does not match the required 32 byte length")]
    InvalidKeySize,

    #[error(transparent)]
    Encode(#[from] EncodeError),

    #[error(transparent)]
    Decode(#[from] DecodeError),
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use p2panda_core::rng::Rng;

    use crate::test_utils::MemberId;

    use super::{GroupSecret, SecretBundle, Seen};

    type TestSecretBundle = SecretBundle<MemberId, u32>;

    #[test]
    fn dead_before_and_latest() {
        let rng = Rng::from_seed([1; 32]);

        let [alice, bob, charlie, dave]: [MemberId; 4] = [0, 1, 2, 3];
        let [op1, op2, op3, op4, r1]: [u32; 5] = [1, 2, 3, 4, 5];

        let s1 = GroupSecret::from_rng(&rng);
        let s2 = GroupSecret::from_rng(&rng);
        let s3 = GroupSecret::from_rng(&rng);

        // Alice creates the group with Bob and Charlie and introduces s1.
        let y = TestSecretBundle::init();
        let y = TestSecretBundle::record_operation(y, op1, alice, &[], Some(s1.id()), &[]);
        let y = TestSecretBundle::add_known_by(y, bob, &[s1.id()]);
        let y = TestSecretBundle::add_known_by(y, charlie, &[s1.id()]);
        let y = TestSecretBundle::insert_secret(y, s1.clone());
        assert_eq!(y.latest_secret(), Some(&s1));

        // Bob adds Dave who receives s1, no new secret is introduced.
        let y = TestSecretBundle::record_operation(y, op2, bob, &[op1], None, &[]);
        let y = TestSecretBundle::add_known_by(y, dave, &[s1.id()]);
        assert_eq!(
            y.secrets[&s1.id()].known_by,
            HashSet::from([alice, bob, charlie, dave])
        );

        // Bob updates with s2 and sends it to Alice, Charlie and Dave.
        let y = TestSecretBundle::record_operation(y, op3, bob, &[op2], Some(s2.id()), &[]);
        let y = TestSecretBundle::add_known_by(y, alice, &[s2.id()]);
        let y = TestSecretBundle::add_known_by(y, charlie, &[s2.id()]);
        let y = TestSecretBundle::add_known_by(y, dave, &[s2.id()]);
        let y = TestSecretBundle::insert_secret(y, s2.clone());
        assert!(y.is_secret_before(&s1.id(), &s2.id()));
        assert_eq!(y.latest_secret(), Some(&s2));

        // Concurrently Alice removes Charlie (attenuation r1), introduces s3 and sends it to Bob.
        let y = TestSecretBundle::record_operation(y, op4, alice, &[op1], Some(s3.id()), &[r1]);
        let y = TestSecretBundle::add_known_by(y, bob, &[s3.id()]);
        let y = TestSecretBundle::insert_secret(y, s3.clone());

        assert_eq!(
            y.seen[&op3],
            Seen {
                secrets: HashSet::from([s1.id(), s2.id()]),
                attenuations: HashSet::new(),
            }
        );
        assert_eq!(
            y.seen[&op4],
            Seen {
                secrets: HashSet::from([s1.id(), s3.id()]),
                attenuations: HashSet::from([r1]),
            }
        );

        // Only s3 has seen the removal of Charlie.
        assert!(y.is_secret_dead(&s1.id()));
        assert!(y.is_secret_dead(&s2.id()));
        assert!(!y.is_secret_dead(&s3.id()));

        // s1 is before s3, s2 and s3 are concurrent.
        assert!(y.is_secret_before(&s1.id(), &s3.id()));
        assert!(!y.is_secret_before(&s2.id(), &s3.id()));
        assert!(!y.is_secret_before(&s3.id(), &s2.id()));

        assert_eq!(y.latest_secret(), Some(&s3));

        // Dave misses s3.
        assert_eq!(y.secrets[&s3.id()].known_by, HashSet::from([alice, bob]));
    }

    #[test]
    fn concurrent_secrets() {
        let rng = Rng::from_seed([1; 32]);

        let [alice, bob]: [MemberId; 2] = [0, 1];
        let [op1, op2, op3, op4]: [u32; 4] = [1, 2, 3, 4];

        let s1 = GroupSecret::from_rng(&rng);
        let s2 = GroupSecret::from_rng(&rng);
        let s3 = GroupSecret::from_rng(&rng);
        let s4 = GroupSecret::from_rng(&rng);

        let y = TestSecretBundle::init();
        let y = TestSecretBundle::record_operation(y, op1, alice, &[], Some(s1.id()), &[]);

        // Alice and Bob update concurrently, the order of processing does not matter.
        let y = {
            let y_1 = TestSecretBundle::record_operation(
                y.clone(),
                op2,
                alice,
                &[op1],
                Some(s2.id()),
                &[],
            );
            let y_1 = TestSecretBundle::record_operation(y_1, op3, bob, &[op1], Some(s3.id()), &[]);
            let y_2 = TestSecretBundle::record_operation(y, op3, bob, &[op1], Some(s3.id()), &[]);
            let y_2 =
                TestSecretBundle::record_operation(y_2, op2, alice, &[op1], Some(s2.id()), &[]);
            assert_eq!(y_1, y_2);
            y_1
        };

        // We don't hold any secret yet.
        assert_eq!(y.latest_secret(), None);

        // We only use what we hold, even if there are later secrets.
        let y = TestSecretBundle::insert_secret(y, s1.clone());
        assert_eq!(y.latest_secret(), Some(&s1));

        // The larger id wins for concurrent secrets.
        let y = TestSecretBundle::insert_secret(y, s2.clone());
        let y = TestSecretBundle::insert_secret(y, s3.clone());
        let expected = if s2.id() > s3.id() { &s2 } else { &s3 };
        assert_eq!(y.latest_secret(), Some(expected));

        // A secret which has seen both is the latest.
        let y = TestSecretBundle::record_operation(y, op4, bob, &[op2, op3], Some(s4.id()), &[]);
        let y = TestSecretBundle::insert_secret(y, s4.clone());
        assert!(y.is_secret_before(&s2.id(), &s4.id()));
        assert!(y.is_secret_before(&s3.id(), &s4.id()));
        assert_eq!(y.latest_secret(), Some(&s4));
    }
}
