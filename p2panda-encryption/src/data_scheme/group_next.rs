// SPDX-License-Identifier: MIT OR Apache-2.0

use std::marker::PhantomData;

use p2panda_core::rng::Rng;
use p2panda_core::traits::{Digest, Provenance};
use p2panda_core::{Author, OperationId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::data_scheme::dcgka_next::{
    ControlMessage, Dcgka, DcgkaError, DcgkaState, DirectMessage,
};
use crate::data_scheme::group_secret_next::{
    GroupSecret, GroupSecretId, SecretBundle, SecretBundleState,
};
use crate::key_bundle::LongTermKeyBundle;
use crate::traits::{
    GroupMembership, IdentityManager, IdentityRegistry, PreKeyManager, PreKeyRegistry,
};

pub trait Forge<ID, OP>
where
    ID: Author,
    OP: OperationId,
{
    type Operation: KeyAgreementOperation<ID, OP>;

    type Error: std::error::Error;

    fn verifying_key(&self) -> ID;

    fn forge(&self) -> impl Future<Output = Result<Self::Operation, Self::Error>>;
}

pub trait KeyAgreementOperation<ID: Author, OP: OperationId>: Provenance<ID> + Digest<OP> {
    fn action(&self) -> ControlMessage<OP>;

    /// A single direct message contains a list of group secrets we send to a specific member. Only
    /// the latest group secrets somebody misses are sent, peers can use them to "decrypt back" to
    /// older group secrets.
    fn direct_messages(&self) -> Vec<DirectMessage<ID>>;

    /// Previous group secrets (the secrets themselves, not only their ids) needed to decrypt past
    /// operations.
    ///
    /// This allows us to progressively "reveal" group secrets to a new member by only sending them
    /// a starting point (group secret chain). They can traverse and decrypt the tree backwards to
    /// gain all previous group secrets.
    fn previous_secrets(&self) -> Vec<GroupSecret>;
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "test_utils"), derive(Clone))]
pub struct EncryptionGroup<ID, OP, F, PKI, DGM, KMG> {
    _marker: PhantomData<(ID, OP, F, PKI, DGM, KMG)>,
}

pub struct EncryptionState<ID, OP, F, PKI, DGM, KMG>
where
    ID: Author,
    OP: OperationId,
    F: Forge<ID, OP>,
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    PKI::State: Clone,
    DGM: GroupMembership<ID, OP>,
    KMG: IdentityManager<KMG::State> + PreKeyManager,
    KMG::State: Clone,
{
    pub my_id: ID,
    pub forge: F,
    pub dcgka: DcgkaState<ID, OP, PKI, DGM, KMG>,
    pub secrets: SecretBundleState,
    _marker: PhantomData<OP>,
}

impl<ID, OP, F, PKI, DGM, KMG> EncryptionGroup<ID, OP, F, PKI, DGM, KMG>
where
    ID: Author,
    OP: OperationId,
    F: Forge<ID, OP>,
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    PKI::State: Clone,
    DGM: GroupMembership<ID, OP>,
    KMG: IdentityManager<KMG::State> + PreKeyManager,
    KMG::State: Clone,
{
    pub fn init(
        my_id: ID,
        forge: F,
        my_keys: KMG::State,
        pki: PKI::State,
        dgm: DGM::State,
    ) -> EncryptionState<ID, OP, F, PKI, DGM, KMG> {
        EncryptionState {
            my_id,
            forge,
            dcgka: Dcgka::init(my_id, my_keys, pki, dgm),
            secrets: SecretBundle::init(),
            _marker: PhantomData,
        }
    }

    pub fn create(
        mut y: EncryptionState<ID, OP, F, PKI, DGM, KMG>,
        initial_members: Vec<ID>,
        rng: &Rng,
    ) -> GroupResult<F::Operation, ID, OP, F, PKI, DGM, KMG> {
        // Generate new group secret.
        let group_secret = GroupSecret::from_rng(&rng);

        // Create new group with initial members.
        let (y_dcgka_i, pre) = Dcgka::create(y.dcgka, initial_members, &group_secret, rng)?;
        y.dcgka = y_dcgka_i;

        todo!();
    }

    pub fn incorporate(
        mut y: EncryptionState<ID, OP, F, PKI, DGM, KMG>,
        next_members: Vec<ID>,
        attenuation_ids: Vec<OP>,
    ) -> GroupResult<Vec<F::Operation>, ID, OP, F, PKI, DGM, KMG> {
        todo!();
    }

    pub fn update(
        mut y: EncryptionState<ID, OP, F, PKI, DGM, KMG>,
    ) -> GroupResult<F::Operation, ID, OP, F, PKI, DGM, KMG> {
        todo!();
    }
}

pub type GroupResult<T, ID, OP, F, PKI, DGM, KMG> =
    Result<(EncryptionState<ID, OP, F, PKI, DGM, KMG>, T), GroupError<ID, OP, PKI, DGM, KMG>>;

#[derive(Debug, Error)]
pub enum GroupError<ID, OP, PKI, DGM, KMG>
where
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    DGM: GroupMembership<ID, OP>,
    KMG: PreKeyManager,
{
    #[error(transparent)]
    Dcgka(#[from] DcgkaError<ID, OP, PKI, DGM, KMG>),
}
