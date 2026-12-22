// SPDX-License-Identifier: MIT OR Apache-2.0

//! Methods to create and maintain multiple secrets known by a group which are used to encrypt and
//! decrypt data.
use std::collections::HashMap;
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

/// Group secrets can be used multiple times and are dropped never or manually by the application,
/// thus providing a weaker forward secrecy than p2panda's "message encryption" scheme.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSecret(Secret<GROUP_SECRET_SIZE>);

impl GroupSecret {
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

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "test_utils"), derive(Clone))]
pub struct GroupSecretInfo<ID, OP> {
    pub id: GroupSecretId,

    /// AEAD key, if we hold it.
    pub secret: Option<GroupSecret>,

    /// Operation which introduced the secret.
    pub introduced_by: OP,

    /// Authors who know the secret.
    pub known_by: Vec<ID>,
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
pub struct SecretBundleState<ID, OP> {
    secrets: HashMap<GroupSecretId, GroupSecretInfo<ID, OP>>,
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
}

impl<ID, OP> SecretBundle<ID, OP> {
    /// Inserts secret into bundle, ignoring duplicates.
    pub fn insert(
        mut y: SecretBundleState<ID, OP>,
        info: GroupSecretInfo<ID, OP>,
    ) -> SecretBundleState<ID, OP> {
        y.secrets.insert(info.id, info);
        y
    }

    /// Initialises empty secret bundle state.
    pub fn init() -> SecretBundleState<ID, OP> {
        SecretBundleState {
            secrets: HashMap::new(),
        }
    }

    /// Generates and returns a new secret.
    ///
    /// The secret is not yet inserted into the bundle, this needs to be done manually.
    pub fn generate(rng: &Rng) -> GroupSecret {
        GroupSecret::from_rng(rng)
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
