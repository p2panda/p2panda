// SPDX-License-Identifier: MIT OR Apache-2.0

use std::marker::PhantomData;

use p2panda_core::rng::Rng;
use p2panda_core::traits::{Digest, Provenance};
use p2panda_core::{Author, OperationId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::data_scheme::dcgka_next::{
    Dcgka, DcgkaError, DcgkaState, DirectMessage, KeyAgreementAction, MembershipChange,
    OperationOutput, ProcessInput,
};
use crate::data_scheme::group_secret_next::{GroupSecret, SecretBundle, SecretBundleState};
use crate::key_bundle::LongTermKeyBundle;
use crate::traits::{IdentityManager, IdentityRegistry, PreKeyManager, PreKeyRegistry};

/// Arguments to forge a key agreement operation.
#[derive(Debug)]
pub struct ForgeArgs<ID, OP> {
    pub action: KeyAgreementAction<OP>,
    pub direct_messages: Vec<DirectMessage<ID>>,
    pub previous_secrets: Vec<GroupSecret>,
}

pub trait Forge<ID, OP>
where
    ID: Author,
    OP: OperationId,
{
    type Operation: KeyAgreementOperation<ID, OP>;

    type Error: std::error::Error;

    fn verifying_key(&self) -> ID;

    /// Creates a new key agreement operation.
    ///
    /// Dependencies for causal ordering need to be managed here by the implementer as this is an
    /// outside concern for `p2panda-encryption`.
    fn forge(&self, args: ForgeArgs<ID, OP>) -> Result<Self::Operation, Self::Error>;
}

pub trait KeyAgreementOperation<ID: Author, OP: OperationId>: Provenance<ID> + Digest<OP> {
    fn action(&self) -> KeyAgreementAction<OP>;

    /// Key agreement operations which need to be processed before this one.
    fn dependencies(&self) -> Vec<OP>;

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

pub struct EncryptionGroup<ID, OP, F, PKI, KMG> {
    _marker: PhantomData<(ID, OP, F, PKI, KMG)>,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "test_utils"), derive(Clone))]
#[serde(bound(
    serialize = "ID: Serialize, OP: Serialize",
    deserialize = "ID: Deserialize<'de>, OP: Deserialize<'de>"
))]
pub struct EncryptionState<ID, OP, PKI, KMG>
where
    ID: Author,
    OP: OperationId,
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    PKI::State: Clone,
    KMG: IdentityManager<KMG::State> + PreKeyManager,
    KMG::State: Clone,
{
    pub my_id: ID,
    pub dcgka: DcgkaState<ID, PKI, KMG>,
    pub secrets: SecretBundleState<ID, OP>,
}

impl<ID, OP, F, PKI, KMG> EncryptionGroup<ID, OP, F, PKI, KMG>
where
    ID: Author,
    OP: OperationId,
    F: Forge<ID, OP>,
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    PKI::State: Clone,
    KMG: IdentityManager<KMG::State> + PreKeyManager,
    KMG::State: Clone,
{
    /// Initialises a new, empty encryption group state.
    pub fn init(
        my_id: ID,
        my_keys: KMG::State,
        pki: PKI::State,
    ) -> EncryptionState<ID, OP, PKI, KMG> {
        EncryptionState {
            my_id,
            dcgka: Dcgka::<ID, OP, PKI, KMG>::init(my_id, my_keys, pki),
            secrets: SecretBundle::init(),
        }
    }

    /// Creates a new encrypted group.
    pub fn create(
        mut y: EncryptionState<ID, OP, PKI, KMG>,
        initial_members: Vec<ID>,
        forge: &F,
        rng: &Rng,
    ) -> GroupResult<F::Operation, ID, OP, F, PKI, KMG> {
        let secret = GroupSecret::from_rng(rng);

        let (y_dcgka_i, output) = Dcgka::create(y.dcgka, initial_members, &secret, rng)?;
        y.dcgka = y_dcgka_i;

        Self::process_local(y, output, Some(secret), forge)
    }

    /// Changes the members of the group, with a new secret if somebody might have lost access.
    ///
    /// Incorporation is a form of applying any state changes of a DGM (decentralised group
    /// management) solution into our encrypted group context. For this the DGM needs to provide two
    /// arguments to inform the key agreement scheme. First we need to know who are the
    /// `next_members` and _if_ some members have been possibly removed by this action we need to
    /// name the identifiers of the auth operations `attenuation_ids` who might cause this change.
    ///
    /// This is arguably a fairly abstract way to manage membership but accounts for a couple of
    /// concurrency edge cases which are further discussed in the p2panda-encryption specification.
    ///
    /// ## Membership changes
    ///
    /// It's possible to add new members into a group, remove them, remove ourselves or simply
    /// incorporate an auth state change which doesn't have any effect on the key agreement state
    /// ("no-op"). All of these different cases are covered by the "incorporate" method, it's
    /// possible to add _and_ remove different members within one incorporation.
    ///
    /// ## Attenuations
    ///
    /// Attentuations are auth operations which take away any sort of "power" from the perspective
    /// of the auth policy. This can be an explicit removal but also any form of demotion, for
    /// example lowering the access level of a member.
    ///
    /// They need to _always_ be named for the key agreement state, even if it didn't cause any
    /// actual membership removal from our local perspective. Any future concurrent operation might
    /// actually cause a removal related to this attenuation and we need to track them properly to
    /// assure correct knowledge about the confidentiality of the group.
    ///
    /// Depending on the auth implementation it's possible to name "too many" attenuations for the
    /// key agreement scheme, causing unnecessary secret rotations, however, calling one "too less"
    /// would potentially break confidentiality as we can't reason about all concurrency cases
    /// beforehand.
    ///
    /// ## Self removals
    ///
    /// We can remove ourselves by creating an auth operation causing our removal and then naming it
    /// as an attenuation, not including ourselves in the `next_members` set.
    ///
    /// Any higher-level logic needs to track if we are still inside of the group after this has
    /// been incorporated and inform other layers about it.
    ///
    /// ## No changes
    ///
    /// If no membership has changed and no attenuations were mentioned we can still publish a
    /// "no-op" key agreement operation, simply to acknowledge a changed auth state.
    pub fn incorporate(
        mut y: EncryptionState<ID, OP, PKI, KMG>,
        next_members: Vec<ID>,
        attenuation_ids: Vec<OP>,
        forge: &F,
        rng: &Rng,
    ) -> GroupResult<Vec<F::Operation>, ID, OP, F, PKI, KMG> {
        let (membership_change, secret) = if attenuation_ids.is_empty() {
            // Only new members have been added to the group. No new secret need to be generated.
            (MembershipChange::NoAttenuation, None)
        } else if next_members.contains(&y.my_id) {
            // One or more members might have been removed from the group. Since we are still in the
            // group ourselves we can introduce a new secret for post-compromise security.
            let secret = GroupSecret::from_rng(rng);

            (
                MembershipChange::Attenuation {
                    attenuation_ids,
                    new_secret: secret.clone(),
                },
                Some(secret),
            )
        } else {
            // We've removed ourselves and will inform the remaining members about this. We can't
            // introduce a new group secret, a remaining member will need to react and provide it.
            (MembershipChange::SelfRemoval { attenuation_ids }, None)
        };

        let (y_dcgka_i, output) = Dcgka::incorporate(
            y.dcgka,
            next_members,
            membership_change,
            // TODO: Needs to only be the latest secret, but we don't have the "chain" yet.
            y.secrets.secrets(),
            rng,
        )?;
        y.dcgka = y_dcgka_i;

        let (y_i, operation) = Self::process_local(y, output, secret, forge)?;

        Ok((y_i, vec![operation]))
    }

    /// Provides all current members with a new secret.
    //
    // TODO: Do we want to expose this method? It will get called automatically and optional updates
    // do not have much function without forward secrecy.
    pub fn update(
        mut y: EncryptionState<ID, OP, PKI, KMG>,
        forge: &F,
        rng: &Rng,
    ) -> GroupResult<F::Operation, ID, OP, F, PKI, KMG> {
        let secret = GroupSecret::from_rng(rng);

        let (y_dcgka_i, output) = Dcgka::update(y.dcgka, &secret, rng)?;
        y.dcgka = y_dcgka_i;

        Self::process_local(y, output, Some(secret), forge)
    }

    /// Processes a remote operation.
    pub fn process_remote(
        mut y: EncryptionState<ID, OP, PKI, KMG>,
        next_members: Vec<ID>,
        operation: &F::Operation,
    ) -> GroupResult<Option<F::Operation>, ID, OP, F, PKI, KMG> {
        let direct_message = operation.direct_messages().into_iter().find(|message| {
            // TODO: Technically we only receive direct messages here for us so this filter is a bit
            // useless? Any envelope scheme will attempt "peeking" at decrypting at direct messages
            // addressed to us and deliver them further here.
            message.recipient == y.my_id
        });

        let (y_dcgka_i, secrets) = Dcgka::process(
            y.dcgka,
            ProcessInput {
                seq: operation.hash(),
                sender: operation.author(),
                next_members,
                action: operation.action(),
                direct_message,
            },
        )?;
        y.dcgka = y_dcgka_i;

        let y_i = Self::process_secrets(y, operation, secrets);

        // TODO: React with UPDATE or FORWARD.

        Ok((y_i, None))
    }

    /// Process a locally applied change to the key agreement state.
    ///
    /// This forges a new key agreement operation internally which needs to be published and
    /// persists the newly generated secret (if any given) in our secrets bundle.
    fn process_local(
        y: EncryptionState<ID, OP, PKI, KMG>,
        output: OperationOutput<ID, OP>,
        secret: Option<GroupSecret>,
        forge: &F,
    ) -> GroupResult<F::Operation, ID, OP, F, PKI, KMG> {
        let operation = forge
            .forge(ForgeArgs {
                action: output.action,
                direct_messages: output.direct_messages,
                previous_secrets: Vec::new(), // TODO: Secrets chain.
            })
            .map_err(GroupError::Forge)?;

        let y_i = Self::process_secrets(y, &operation, Vec::from_iter(secret));

        Ok((y_i, operation))
    }

    /// Takes what an operation has seen, who knows which secret after it and the secrets we've
    /// learned from it into our state.
    fn process_secrets(
        mut y: EncryptionState<ID, OP, PKI, KMG>,
        operation: &F::Operation,
        secrets: Vec<GroupSecret>,
    ) -> EncryptionState<ID, OP, PKI, KMG> {
        let author = operation.author();

        let (group_secret_id, attenuation_ids) = match operation.action() {
            KeyAgreementAction::Create { group_secret_id }
            | KeyAgreementAction::Update { group_secret_id } => (Some(group_secret_id), Vec::new()),
            KeyAgreementAction::Incorporate {
                attenuation_ids,
                group_secret_id,
            } => (group_secret_id, attenuation_ids),
            KeyAgreementAction::Forward => (None, Vec::new()),
        };

        y.secrets = SecretBundle::record_operation(
            y.secrets,
            operation.hash(),
            author,
            &operation.dependencies(),
            group_secret_id,
            &attenuation_ids,
        );

        // The author and recipient of a direct message know the secrets inside of it.
        for direct_message in operation.direct_messages() {
            for id in [author, direct_message.recipient] {
                y.secrets =
                    SecretBundle::add_known_by(y.secrets, id, &direct_message.group_secret_ids);
            }
        }

        for secret in secrets {
            y.secrets = SecretBundle::insert_secret(y.secrets, secret);
        }

        y
    }
}

pub type GroupResult<T, ID, OP, F, PKI, KMG> =
    Result<(EncryptionState<ID, OP, PKI, KMG>, T), GroupError<ID, OP, F, PKI, KMG>>;

#[derive(Debug, Error)]
pub enum GroupError<ID, OP, F, PKI, KMG>
where
    ID: Author,
    OP: OperationId,
    F: Forge<ID, OP>,
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    KMG: PreKeyManager,
{
    #[error(transparent)]
    Dcgka(#[from] DcgkaError<ID, PKI, KMG>),

    #[error("failed forging operation: {0}")]
    Forge(F::Error),
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::convert::Infallible;

    use p2panda_core::rng::Rng;
    use p2panda_core::traits::{Digest, Provenance};

    use crate::crypto::x25519::SecretKey;
    use crate::data_scheme::dcgka_next::DirectMessage;
    use crate::data_scheme::group_secret_next::GroupSecret;
    use crate::key_bundle::Lifetime;
    use crate::key_manager::KeyManager;
    use crate::key_registry::KeyRegistry;
    use crate::test_utils::{MemberId, MessageId};
    use crate::traits::PreKeyManager;

    use super::{
        EncryptionGroup, EncryptionState, Forge, ForgeArgs, KeyAgreementAction,
        KeyAgreementOperation,
    };

    type TestGroupState = EncryptionState<MemberId, MessageId, KeyRegistry<MemberId>, KeyManager>;

    #[derive(Debug)]
    struct TestOperation {
        sender: MemberId,
        id: MessageId,
        action: KeyAgreementAction<MessageId>,
        dependencies: Vec<MessageId>,
        direct_messages: Vec<DirectMessage<MemberId>>,
        previous_secrets: Vec<GroupSecret>,
    }

    impl Digest<MessageId> for TestOperation {
        fn hash(&self) -> MessageId {
            self.id
        }
    }

    impl Provenance<MemberId> for TestOperation {
        fn author(&self) -> MemberId {
            self.sender
        }

        fn verify(&self) -> bool {
            unreachable!()
        }
    }

    impl KeyAgreementOperation<MemberId, MessageId> for TestOperation {
        fn action(&self) -> KeyAgreementAction<MessageId> {
            self.action.clone()
        }

        fn dependencies(&self) -> Vec<MessageId> {
            self.dependencies.clone()
        }

        fn direct_messages(&self) -> Vec<DirectMessage<MemberId>> {
            self.direct_messages.clone()
        }

        fn previous_secrets(&self) -> Vec<GroupSecret> {
            self.previous_secrets.clone()
        }
    }

    #[derive(Debug)]
    struct TestForge {
        my_id: MemberId,
        next_message_id: RefCell<MessageId>,
        dependencies: RefCell<Vec<MessageId>>,
    }

    impl TestForge {
        pub fn new(my_id: MemberId) -> Self {
            Self {
                my_id,
                next_message_id: RefCell::new(MessageId {
                    sender: my_id,
                    seq: 0,
                }),
                dependencies: RefCell::new(Vec::new()),
            }
        }
    }

    impl Forge<MemberId, MessageId> for TestForge {
        type Operation = TestOperation;

        type Error = Infallible;

        fn verifying_key(&self) -> MemberId {
            self.my_id
        }

        fn forge(
            &self,
            args: ForgeArgs<MemberId, MessageId>,
        ) -> Result<Self::Operation, Self::Error> {
            let id = self.next_message_id.clone().into_inner();

            let operation = TestOperation {
                sender: self.my_id,
                id,
                action: args.action,
                direct_messages: args.direct_messages,
                previous_secrets: args.previous_secrets,
                // Our own operation is the only dependency of the next one, tests need to set
                // them manually after processing remote operations.
                dependencies: self.dependencies.replace(vec![id]),
            };

            self.next_message_id.replace_with(|previous| {
                previous.seq = previous.seq + 1;
                *previous
            });

            Ok(operation)
        }
    }

    #[test]
    fn it_works() {
        let rng = Rng::from_seed([1; 32]);

        let alice: MemberId = 1;
        let bob: MemberId = 2;
        let charlie: MemberId = 3;

        // Establish prekey material states for Alice, Bob and Charlie.

        let alice_manager = {
            let identity_secret = SecretKey::from_bytes(rng.random_array());
            KeyManager::init_and_generate_prekey(&identity_secret, Lifetime::default(), &rng)
                .unwrap()
        };
        let alice_registry = KeyRegistry::<MemberId>::init();

        let bob_manager = {
            let identity_secret = SecretKey::from_bytes(rng.random_array());
            KeyManager::init_and_generate_prekey(&identity_secret, Lifetime::default(), &rng)
                .unwrap()
        };
        let bob_registry = KeyRegistry::<MemberId>::init();
        let bob_prekey_bundle = KeyManager::prekey_bundle(&bob_manager).unwrap();

        let charlie_manager = {
            let identity_secret = SecretKey::from_bytes(rng.random_array());
            KeyManager::init_and_generate_prekey(&identity_secret, Lifetime::default(), &rng)
                .unwrap()
        };
        let _charlie_registry = KeyRegistry::<MemberId>::init();
        let charlie_prekey_bundle = KeyManager::prekey_bundle(&charlie_manager).unwrap();

        // Alice registers Bob's and Charlie's prekeys, Bob registers Charlie's prekeys.

        let alice_registry =
            KeyRegistry::add_longterm_bundle(alice_registry, bob, bob_prekey_bundle).unwrap();
        let alice_registry = KeyRegistry::add_longterm_bundle(
            alice_registry,
            charlie,
            charlie_prekey_bundle.clone(),
        )
        .unwrap();
        let bob_registry =
            KeyRegistry::add_longterm_bundle(bob_registry, charlie, charlie_prekey_bundle).unwrap();

        // Alice creates a group with Bob and Charlie.

        let alice_y: TestGroupState = EncryptionGroup::<
            MemberId,
            MessageId,
            TestForge,
            KeyRegistry<MemberId>,
            KeyManager,
        >::init(alice, alice_manager, alice_registry);

        let alice_forge = TestForge::new(alice);

        let (alice_y, alice_op_1) =
            EncryptionGroup::create(alice_y, vec![alice, bob, charlie], &alice_forge, &rng)
                .unwrap();

        // Bob processes it and learns about the same secret.

        let bob_y: TestGroupState = EncryptionGroup::<
            MemberId,
            MessageId,
            TestForge,
            KeyRegistry<MemberId>,
            KeyManager,
        >::init(bob, bob_manager, bob_registry);

        let bob_forge = TestForge::new(bob);

        let (bob_y, _) = EncryptionGroup::<_, _, TestForge, _, _>::process_remote(
            bob_y,
            vec![alice, bob, charlie],
            &alice_op_1,
        )
        .unwrap();
        bob_forge.dependencies.replace(vec![alice_op_1.id]);

        let secret_1 = alice_y.secrets.latest_secret().unwrap().clone();
        assert_eq!(bob_y.secrets.latest_secret(), Some(&secret_1));

        // Bob updates the group, both use the new secret from now on.

        let (bob_y, bob_op_1) = EncryptionGroup::update(bob_y, &bob_forge, &rng).unwrap();

        let (alice_y, _) = EncryptionGroup::<_, _, TestForge, _, _>::process_remote(
            alice_y,
            vec![alice, bob, charlie],
            &bob_op_1,
        )
        .unwrap();
        alice_forge.dependencies.replace(vec![bob_op_1.id]);

        let secret_2 = bob_y.secrets.latest_secret().unwrap().clone();
        assert!(
            alice_y
                .secrets
                .is_secret_before(&secret_1.id(), &secret_2.id())
        );
        assert_eq!(alice_y.secrets.latest_secret(), Some(&secret_2));
    }
}
