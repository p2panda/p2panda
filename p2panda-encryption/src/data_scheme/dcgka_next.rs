// SPDX-License-Identifier: MIT OR Apache-2.0

//! A decentralized continuous group key agreement protocol (DCGKA) for p2panda's "data encryption"
//! scheme with forward secrecy and post-compromise security.
//!
//! This uses the 2SM (Two-Party Secure Messaging) key agreement scheme internally with strong
//! forward secrecy guarantees.
use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Display};
use std::marker::PhantomData;

use p2panda_core::cbor::{decode_cbor, encode_cbor};
use p2panda_core::rng::Rng;
use p2panda_core::{Author, OperationId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::data_scheme::group_secret_next::{GroupSecret, GroupSecretError, GroupSecretId};
use crate::key_bundle::LongTermKeyBundle;
use crate::traits::{IdentityManager, IdentityRegistry, PreKeyManager, PreKeyRegistry};
use crate::two_party::{TwoParty, TwoPartyError, TwoPartyMessage, TwoPartyState};

/// A decentralized continuous group key agreement protocol (DCGKA) for p2panda's "data encryption"
/// scheme with post-compromise security.
pub struct Dcgka<ID, OP, PKI, KMG> {
    _marker: PhantomData<(ID, OP, PKI, KMG)>,
}

/// Serializable state of "data encryption" DCGKA (for persistence).
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "test_utils"), derive(Clone))]
pub struct DcgkaState<ID, PKI, KMG>
where
    ID: Author,
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    KMG: IdentityManager<KMG::State> + PreKeyManager,
{
    /// Public Key Infrastructure (PKI). From here we retrieve the identity keys and long-term
    /// pre-key bundles for each member to do 2SM.
    pub pki: PKI::State,

    /// Our own key manager state holding the secret parts for our own identity keys and published
    /// long-term pre-key bundles so we can do 2SM.
    pub my_keys: KMG::State,

    /// Our id which is used as a unique handle inside this group.
    pub my_id: ID,

    /// Handlers for each member to manage the "Two-Party Secure Messaging" (2SM) key-agreement
    /// protocol as specified in the paper.
    pub two_party: HashMap<ID, TwoPartyState<LongTermKeyBundle>>,

    /// Current members of the group.
    pub members: HashSet<ID>,
}

impl<ID, OP, PKI, KMG> Dcgka<ID, OP, PKI, KMG>
where
    ID: Author,
    OP: OperationId,
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    KMG: IdentityManager<KMG::State> + PreKeyManager,
{
    /// Returns new DCGKA state with our own identity and key managers.
    ///
    /// Use this when creating a new group or before accepting an invitation to an existing one.
    pub fn init(my_id: ID, my_keys: KMG::State, pki: PKI::State) -> DcgkaState<ID, PKI, KMG> {
        DcgkaState {
            pki,
            my_id,
            my_keys,
            two_party: HashMap::new(),
            members: HashSet::new(),
        }
    }

    /// Processes a remote control message.
    pub fn process(
        mut y: DcgkaState<ID, PKI, KMG>,
        input: ProcessInput<ID, OP>,
    ) -> DcgkaResult<ID, PKI, KMG, Vec<GroupSecret>> {
        y.members = HashSet::from_iter(input.next_members);

        let Some(direct_message) = input.direct_message else {
            return Ok((y, Vec::new()));
        };

        if direct_message.recipient != y.my_id {
            return Err(DcgkaError::NotOurDirectMessage(
                y.my_id,
                direct_message.recipient,
            ));
        }

        let (y_i, plaintext) = Self::decrypt_from(y, &input.sender, direct_message.ciphertext)?;
        let secrets: Vec<GroupSecret> =
            decode_cbor(&plaintext[..]).map_err(GroupSecretError::from)?;

        Ok((y_i, secrets))
    }

    /// Creates a new group with an initial secret.
    pub fn create(
        mut y: DcgkaState<ID, PKI, KMG>,
        initial_members: Vec<ID>,
        group_secret: &GroupSecret,
        rng: &Rng,
    ) -> DcgkaResult<ID, PKI, KMG, OperationOutput<ID, OP>> {
        // De-duplicate members and make sure we are part of the set.
        y.members = HashSet::from_iter(initial_members);
        y.members.insert(y.my_id);

        let control_message = KeyAgreementAction::Create {
            group_secret_id: group_secret.id(),
        };
        let recipients = y.members.clone();

        Self::distribute(
            y,
            control_message,
            recipients,
            std::slice::from_ref(group_secret),
            rng,
        )
    }

    /// Changes the members of the group, with a new secret if somebody might have lost access.
    ///
    /// For every other member we send them the `latest_group_secrets` we hold and they do not know
    /// yet in a direct message (also dead ones). What these transitively lead to is not sent. A
    /// member who knows everything from our perspective gets no direct message.
    pub fn incorporate(
        mut y: DcgkaState<ID, PKI, KMG>,
        next_members: Vec<ID>,
        membership_change: MembershipChange<OP>,
        mut latest_group_secrets: Vec<GroupSecret>,
        rng: &Rng,
    ) -> DcgkaResult<ID, PKI, KMG, OperationOutput<ID, OP>> {
        let next_members = HashSet::from_iter(next_members);
        let added = next_members.difference(&y.members).copied().collect();
        y.members = next_members;

        let (attenuation_ids, group_secret_id, recipients) = match membership_change {
            MembershipChange::NoAttenuation => (Vec::new(), None, added),
            MembershipChange::Attenuation {
                attenuation_ids,
                new_secret,
            } => {
                let group_secret_id = new_secret.id();
                latest_group_secrets.push(new_secret);
                (attenuation_ids, Some(group_secret_id), y.members.clone())
            }
            MembershipChange::SelfRemoval { attenuation_ids } => {
                (attenuation_ids, None, y.members.clone())
            }
        };

        let control_message = KeyAgreementAction::Incorporate {
            attenuation_ids,
            group_secret_id,
        };

        // TODO: With the secret chain in place we only need to send the latest secrets.
        Self::distribute(y, control_message, recipients, &latest_group_secrets, rng)
    }

    /// Establishes a new secret for the group.
    pub fn update(
        y: DcgkaState<ID, PKI, KMG>,
        group_secret: &GroupSecret,
        rng: &Rng,
    ) -> DcgkaResult<ID, PKI, KMG, OperationOutput<ID, OP>> {
        let control_message = KeyAgreementAction::Update {
            group_secret_id: group_secret.id(),
        };
        let recipients = y.members.clone();

        Self::distribute(
            y,
            control_message,
            recipients,
            std::slice::from_ref(group_secret),
            rng,
        )
    }

    /// Encrypts secrets towards every recipient, except of ourselves.
    //
    // TODO: Make this a trait to allow different key distribution schemes.
    fn distribute(
        mut y: DcgkaState<ID, PKI, KMG>,
        action: KeyAgreementAction<OP>,
        recipients: HashSet<ID>,
        group_secrets: &[GroupSecret],
        rng: &Rng,
    ) -> DcgkaResult<ID, PKI, KMG, OperationOutput<ID, OP>> {
        let mut recipients = Vec::from_iter(recipients);
        recipients.retain(|id| id != &y.my_id);
        recipients.sort(); // Sort for deterministic testing.

        // TODO: Proper, versioned encoding.
        let plaintext = encode_cbor(&group_secrets).map_err(GroupSecretError::from)?;
        let mut direct_messages = Vec::with_capacity(recipients.len());
        for recipient in recipients {
            let (y_i, ciphertext) = Self::encrypt_to(y, &recipient, &plaintext, rng)?;
            y = y_i;
            direct_messages.push(DirectMessage {
                recipient,
                group_secret_ids: group_secrets.iter().map(|secret| secret.id()).collect(),
                ciphertext,
            });
        }

        Ok((
            y,
            OperationOutput {
                action,
                direct_messages,
            },
        ))
    }

    /// Uses 2SM to encrypt a direct message for another group member. The first time a message is
    /// encrypted to a particular recipient ID, the 2SM protocol state is initialised and stored in
    /// γ.2sm[ID]. We then use 2SM-Send to encrypt the message, and store the updated protocol
    /// state in γ.
    fn encrypt_to(
        mut y: DcgkaState<ID, PKI, KMG>,
        recipient: &ID,
        plaintext: &[u8],
        rng: &Rng,
    ) -> DcgkaResult<ID, PKI, KMG, TwoPartyMessage> {
        let y_2sm = match y.two_party.remove(recipient) {
            Some(y_2sm) => y_2sm,
            None => {
                let (pki_i, prekey_bundle) = PKI::key_bundle(y.pki, recipient)
                    .map_err(|err| DcgkaError::PreKeyRegistry(err))?;
                y.pki = pki_i;
                let prekey_bundle = prekey_bundle.ok_or(DcgkaError::MissingPreKeys(*recipient))?;
                TwoParty::<KMG, LongTermKeyBundle>::init_to_send(prekey_bundle)
            }
        };
        let (y_2sm_i, ciphertext) =
            TwoParty::<KMG, LongTermKeyBundle>::send(y_2sm, &y.my_keys, plaintext, rng)?;
        y.two_party.insert(*recipient, y_2sm_i);
        Ok((y, ciphertext))
    }

    /// Is the reverse of encrypt_to. It similarly initialises the protocol state on first use, and
    /// then uses 2SM-Receive to decrypt the ciphertext, with the protocol state stored in
    /// γ.2sm[ID].
    fn decrypt_from(
        mut y: DcgkaState<ID, PKI, KMG>,
        sender: &ID,
        ciphertext: TwoPartyMessage,
    ) -> DcgkaResult<ID, PKI, KMG, Vec<u8>> {
        let y_2sm = match y.two_party.remove(sender) {
            Some(y_2sm) => y_2sm,
            None => TwoParty::<KMG, LongTermKeyBundle>::init_to_receive(),
        };
        let (y_2sm_i, y_my_keys_i, plaintext) =
            TwoParty::<KMG, LongTermKeyBundle>::receive(y_2sm, y.my_keys, ciphertext)?;
        y.my_keys = y_my_keys_i;
        y.two_party.insert(*sender, y_2sm_i);
        Ok((y, plaintext))
    }
}

pub type DcgkaResult<ID, PKI, KMG, T> =
    Result<(DcgkaState<ID, PKI, KMG>, T), DcgkaError<ID, PKI, KMG>>;

/// Describes if somebody might have lost access when the members of a group change.
#[derive(Debug)]
pub enum MembershipChange<OP> {
    /// Nobody lost access, no new secret is needed.
    NoAttenuation,

    /// Somebody might have lost access, all members learn about a new secret.
    Attenuation {
        attenuation_ids: Vec<OP>,
        new_secret: GroupSecret,
    },

    /// We removed ourselves, the remaining members need to introduce a new secret.
    SelfRemoval { attenuation_ids: Vec<OP> },
}

/// Key agreement action that should be broadcast to the group.
///
/// The control message carrying this action changing the key agreement state must be distributed to
/// the other group members through Authenticated Causal Broadcast, calling the process function on
/// the recipient when they are delivered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyAgreementAction<OP> {
    /// A new encrypted group state is created with a first group secret.
    Create { group_secret_id: GroupSecretId },

    /// The members changed: somebody might have been added or lost access. It names the
    /// attenuations and - if there are any - introduces a new group secret (unless the author is
    /// not a member anymore after this action, for example self-removal).
    Incorporate {
        attenuation_ids: Vec<OP>,
        group_secret_id: Option<GroupSecretId>,
    },

    /// We refresh the entropy in the group by introducing a new group secret to all current
    /// members.
    Update { group_secret_id: GroupSecretId },

    /// Send missing group secrets to members who do not hold them, for example because they have
    /// been added concurrently to when a new group secret was introduced.
    Forward,
}

impl<OP> Display for KeyAgreementAction<OP> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Create { .. } => "create",
                Self::Incorporate { .. } => "incorporate",
                Self::Update { .. } => "update",
                Self::Forward { .. } => "forward",
            }
        )
    }
}

/// Arguments required to process a group operation received from another member.
#[derive(Clone, Debug)]
pub struct ProcessInput<ID, OP> {
    /// Sequence number, which consecutively numbers successive control messages from the same
    /// sender.
    pub seq: OP,

    /// Author of this message.
    pub sender: ID,

    /// Resolved set of members after this message.
    pub next_members: Vec<ID>,

    /// Message received from this author.
    pub action: KeyAgreementAction<OP>,

    /// Optional direct message for us.
    ///
    /// Applications need to filter the direct message for the correct recipient before passing it
    /// as an input. There can always only be max. 1 direct message per recipient.
    pub direct_message: Option<DirectMessage<ID>>,
}

/// Calling "create", "incorporate" and "update" returns a control message that should be
/// broadcast to the group and a set of direct messages that should be sent to the regarding
/// members.
#[derive(Debug)]
pub struct OperationOutput<ID, OP> {
    /// Control message that should be broadcast to the group.
    pub action: KeyAgreementAction<OP>,

    /// Set of messages directly to be sent to specific users.
    pub direct_messages: Vec<DirectMessage<ID>>,
}

/// Direct message that should be sent to a single member.
///
/// The direct message must be distributed to the other group members through Authenticated Causal
/// Broadcast, calling the process function on the recipient when they are delivered.
///
/// If direct messages are sent along with a control message, we assume that the direct message for
/// the appropriate recipient is delivered in the same call to process. Our algorithm never sends a
/// direct message without an associated broadcast control message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectMessage<ID> {
    pub recipient: ID,
    pub group_secret_ids: Vec<GroupSecretId>,
    pub ciphertext: TwoPartyMessage,
}

#[derive(Debug, Error)]
pub enum DcgkaError<ID, PKI, KMG>
where
    PKI: IdentityRegistry<ID, PKI::State> + PreKeyRegistry<ID, LongTermKeyBundle>,
    KMG: PreKeyManager,
{
    #[error("direct message recipient mismatch, expected recipient: {1}, actual recipient: {0}")]
    NotOurDirectMessage(ID, ID),

    #[error("failed retrieving bundle from pre key registry: {0}")]
    PreKeyRegistry(<PKI as PreKeyRegistry<ID, LongTermKeyBundle>>::Error),

    #[error("failed retrieving identity from registry: {0}")]
    IdentityRegistry(<PKI as IdentityRegistry<ID, PKI::State>>::Error),

    #[error("missing key bundle for member {0}")]
    MissingPreKeys(ID),

    #[error(transparent)]
    GroupSecret(#[from] GroupSecretError),

    #[error(transparent)]
    KeyManager(KMG::Error),

    #[error(transparent)]
    TwoParty(#[from] TwoPartyError),
}
