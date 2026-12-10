// SPDX-License-Identifier: MIT OR Apache-2.0

//! Members who are part of an encrypted space.
//!
//! They are authors who can publish application messages into a space (when they have "write"
//! access) and / or decrypt incoming ones (when they have "read" access).
//!
//! Every member is identified by its verification key (Ed25519). For initial key-agreement we
//! internally use Signal's X3DH which requires an additional identity key (xEdDSA) and a pre-key
//! (X25519).
//!
//! ## Key bundles
//!
//! Key bundles are used across all spaces to add a member or inform them about a new group secret
//! for the first time. This means that _any_ current member of a group which introduces the first
//! or a new group secret (via a CREATE, REMOVE or UPDATE) needs to have everyone else's key bundles
//! available if these two members have never exchanged any secrets yet.
//!
//! NOTE: This rule currently applies to each space separately, we are currently looking into
//! sharing this "two party" / X3DH key agreement state across all spaces, so we only need to do an
//! initial key agreement with a key bundle _once_ per pair of members across all spaces.
//!
//! See related issue: <https://github.com/p2panda/p2panda/issues/1346>
//!
//! ## Exchanging key bundles
//!
//! The pre-key is published in form of a key bundle in the member's own log. This log is dedicated
//! to only these kinds of messages.
//!
//! Alternatively they can also be shared in a side-channel, for example via a QR code etc. to
//! increase privacy.
//!
//! ## Expiring key bundles
//!
//! Key bundles expire after a configured number of days and need to be renewed for forward secrecy.
//! All connected spaces have to be able to sync the new key bundles.
//!
//! ## Space association
//!
//! Since this log is maintained independent of a particular space we need to explicitly associate
//! it when the space starts to depend on the member's key bundles. This is handled inside the
//! members hook.
use std::sync::Arc;
use std::time::Duration;

use p2panda_core::VerifyingKey;
use p2panda_encryption::key_bundle::{Lifetime, LongTermKeyBundle};
use p2panda_encryption::traits::KeyBundle;
use p2panda_spaces::ActorId;
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{debug, error};

use crate::egress::{DispatchConfig, EgressHandle, EventDeliveryPolicy, EventProcessingPolicy};
use crate::spaces::Group;
use crate::spaces::types::{InnerMember, InnerPendingMember, SpacesManager, SpacesManagerError};

/// Member of an encrypted space.
///
/// A member is an author who can publish application messages into a space (when they have "write"
/// access) and / or decrypt incoming ones (when they have "read" access).
///
/// Every member is identified by it's verification key (Ed25519).
#[derive(Clone, Debug)]
pub struct Member {
    pub(crate) inner: InnerMember,
}

impl Member {
    /// Decode a member from bytes, for example received via a QR code.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, p2panda_spaces::member::MemberError> {
        Ok(Self {
            inner: InnerMember::from_bytes(bytes)?,
        })
    }

    /// Compact byte encoding of this member, for example to share it via a QR code.
    pub fn to_bytes(&self) -> [u8; p2panda_spaces::member::MEMBER_BYTES_LEN] {
        self.inner.to_bytes()
    }

    /// Returns the verifying key (Ed25519) of the member.
    pub fn id(&self) -> ActorId {
        self.inner.id()
    }

    /// Returns the member's key-bundle.
    pub fn key_bundle(&self) -> &LongTermKeyBundle {
        self.inner.key_bundle()
    }

    /// Returns the lifetime of the signed prekey for the member's key-bundle.
    pub fn lifetime(&self) -> &Lifetime {
        self.inner.key_bundle().lifetime()
    }

    /// Verifies the member's key bundle and associated member id.
    pub fn verify(&self) -> Result<(), p2panda_spaces::member::MemberError> {
        self.inner.verify()?;
        Ok(())
    }
}

impl From<Member> for ActorId {
    fn from(value: Member) -> Self {
        value.inner.id()
    }
}

impl From<Member> for p2panda_spaces::member::AuthenticatedMember {
    fn from(value: Member) -> p2panda_spaces::member::AuthenticatedMember {
        value.inner
    }
}

/// Member of a group.
///
/// The member may be an individual or a group. Both are represented by a verifying key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupActor {
    pub(crate) id: ActorId,
    pub(crate) group: bool,
}

impl GroupActor {
    /// Returns the verifying key of the actor.
    pub fn id(&self) -> ActorId {
        self.id
    }

    /// Queries whether the member is itself a group.
    pub fn is_group(&self) -> bool {
        self.group
    }
}

impl From<p2panda_spaces::GroupActor> for GroupActor {
    fn from(actor: p2panda_spaces::GroupActor) -> Self {
        Self {
            id: actor.id(),
            group: actor.is_group(),
        }
    }
}

impl From<p2panda_auth::group::GroupMember<VerifyingKey>> for GroupActor {
    fn from(actor: p2panda_auth::group::GroupMember<VerifyingKey>) -> Self {
        Self {
            id: actor.id(),
            group: actor.is_group(),
        }
    }
}

impl From<Member> for GroupActor {
    fn from(member: Member) -> Self {
        Self {
            id: member.id(),
            group: false,
        }
    }
}

impl From<Group> for GroupActor {
    fn from(group: Group) -> Self {
        Self {
            id: group.id(),
            group: true,
        }
    }
}

impl From<GroupActor> for ActorId {
    fn from(value: GroupActor) -> Self {
        value.id
    }
}

/// Handle to a member whose key bundle might not be known yet.
#[derive(Debug)]
pub struct PendingMember {
    pub(crate) inner: InnerPendingMember,
}

static_assertions::assert_impl_all!(PendingMember: Send, Sync);

impl PendingMember {
    pub fn id(&self) -> ActorId {
        self.inner.id()
    }

    /// Wait until a valid key bundle of the member was received and return it.
    ///
    /// Key bundles arrive through any subscribed space the member is publishing into, or when
    /// registering the member manually. If all known key bundles of the member expired, this waits
    /// for a new one.
    pub async fn registered(self) -> Result<LongTermKeyBundle, MemberError> {
        Ok(self.inner.registered().await?)
    }
}

// TODO(glyph): Something seems a bit off about this error; maybe it's just the naming...it's a
// spaces manager error but we refer to it as `MemberError`. Would be good to track down where and
// how this is used.
/// Error occurred when interacting with a space.
#[derive(Debug, Error)]
#[allow(clippy::large_enum_variant)] // TODO: Reduce size of spaces error types.
pub enum MemberError {
    #[error(transparent)]
    SpacesManager(#[from] SpacesManagerError),

    /// Our own key bundle is missing or expired. This should only occur if the key bundle
    /// background task failed or did not renew our key bundle in time.
    #[error("no valid key bundle available for this node")]
    KeyBundleUnavailable,
}

/// Background task to automatically publish a new member message into all currently active space
/// streams if the associated key bundle is about to expire.
#[derive(Clone, Debug)]
pub struct KeyBundleTask;

impl KeyBundleTask {
    /// Spawns key bundle background task.
    ///
    /// This method awaits until we can be sure at least one valid key bundle was published into the
    /// member's log. This assures that all logic to subscribe to a space causes sync session to be
    /// initialised _after_ the log was checked & populated.
    pub async fn spawn(manager: SpacesManager, egress_handle: EgressHandle) -> Self {
        Self::spawn_inner(manager, egress_handle, CHECK_KEY_BUNDLE_FREQUENCY).await
    }

    #[cfg(test)]
    pub async fn spawn_with_frequency(
        manager: SpacesManager,
        egress_handle: EgressHandle,
        frequency: Duration,
    ) -> Self {
        Self::spawn_inner(manager, egress_handle, frequency).await
    }

    async fn spawn_inner(
        manager: SpacesManager,
        egress_handle: EgressHandle,
        frequency: Duration,
    ) -> Self {
        debug!("key bundle management task started");

        let ready_signal = Arc::new(Notify::new());

        {
            let ready_signal = ready_signal.clone();

            tokio::spawn(renew_expired_key_bundles(
                manager,
                egress_handle,
                ready_signal,
                frequency,
            ));
        }

        // Wait until we've received a "ready" signal from the internal task. Like this we can
        // assure to only return when we know that at least one valid key bundle is already in the
        // member's log. This is especially important when the application starts for the first time
        // or after a long time where the key bundle expired in the meantime.
        //
        // This should prevent potential race conditions of other tasks which assume that at least
        // one valid key bundle should be available.
        ready_signal.notified().await;

        Self
    }
}

const CHECK_KEY_BUNDLE_FREQUENCY: Duration = Duration::from_mins(15);

async fn renew_expired_key_bundles(
    manager: SpacesManager,
    egress_handle: EgressHandle,
    ready_signal: Arc<Notify>,
    frequency: Duration,
) {
    // The interval always fires at start, later in the given frequency. This assures that we always
    // check the current key bundle at least once on process start.
    let mut interval = tokio::time::interval(frequency);

    loop {
        interval.tick().await;

        if let Err(err) = renew_expired_key_bundle(&manager, &egress_handle).await {
            error!("failed to automatically renew key bundle: {}", err);
        }

        // Signal readiness even after a failure to not block startup, we retry on the next tick.
        ready_signal.notify_one();
    }
}

async fn renew_expired_key_bundle(
    manager: &SpacesManager,
    egress_handle: &EgressHandle,
) -> Result<(), SpacesManagerError> {
    // Avoid acquiring a write transaction when no rotation is required.
    if !manager.is_key_bundle_rotation_due().await? {
        return Ok(());
    }

    // Rotation is checked again inside the transaction, `None` means the key bundle was already
    // rotated in the meantime.
    let Some(message) = manager.rotate_key_bundle().await? else {
        return Ok(());
    };

    let operation = message.into_operation();

    debug!(
        seq_num = operation.header.seq_num,
        "key bundle non-existent or about to expire, automatically generate new one"
    );

    let config = DispatchConfig {
        delivery: EventDeliveryPolicy::OnlySpaces,
        processing: EventProcessingPolicy::Disabled,
    };

    // Delivery-only dispatch never fails, failed deliveries are logged.
    let _ = egress_handle
        .dispatch_with_config(operation, &config)
        .await
        .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use p2panda_core::rng::Rng;
    use p2panda_core::test_utils::setup_logging;
    use p2panda_core::{Topic, VerifyingKey};
    use p2panda_spaces::Config;
    use p2panda_store::SqliteStore;
    use p2panda_store::logs::LogStore;
    use tokio_stream::StreamExt;

    use crate::Credentials;
    use crate::egress::{Egress, StreamType};
    use crate::forge::OperationForge;
    use crate::spaces::forge::member_log_id;

    use super::KeyBundleTask;

    async fn get_op_count(store: &SqliteStore, verifying_key: VerifyingKey) -> u32 {
        let result = store
            .get_log_size(&verifying_key, &member_log_id(), None, None)
            .await
            .unwrap();
        result.map(|(op_count, _)| op_count).unwrap_or_default()
    }

    #[tokio::test]
    async fn ensure_key_bundle_after_spawn() {
        setup_logging();

        let credentials = Credentials::generate();
        let store = SqliteStore::temporary().await;
        let egress = Egress::new();

        let spaces_manager = {
            let forge = OperationForge::new(credentials.clone(), store.clone());
            crate::spaces::spaces_manager(
                forge,
                credentials.clone(),
                store.clone(),
                Config::default(),
                Rng::default(),
            )
            .unwrap()
        };

        // 1. At start the member's log is empty.
        assert_eq!(get_op_count(&store, credentials.verifying_key()).await, 0);

        // 2. We launch the background task and expect a first key bundle to be published
        //    automatically in the member's log.
        let _task = KeyBundleTask::spawn(spaces_manager.clone(), egress.handle()).await;
        assert_eq!(get_op_count(&store, credentials.verifying_key()).await, 1);

        // 3. The key bundle exists and is valid. Calling "me" doesn't generate a new one.
        let key_bundle = spaces_manager.me().await.unwrap().into_valid().unwrap();
        assert!(key_bundle.verify().is_ok());
        assert_eq!(get_op_count(&store, credentials.verifying_key()).await, 1);
    }

    #[tokio::test]
    async fn inform_active_spaces_about_new_key_bundles() {
        setup_logging();

        let credentials = Credentials::generate();
        let store = SqliteStore::temporary().await;
        let egress = Egress::new();

        let spaces_manager = {
            let forge = OperationForge::new(credentials.clone(), store.clone());
            crate::spaces::spaces_manager(
                forge,
                credentials.clone(),
                store.clone(),
                // Key bundles should expire before our background task checks next.
                Config {
                    pre_key_lifetime: Duration::from_millis(2000),
                    pre_key_rotate_after: Duration::from_millis(1000),
                },
                Rng::default(),
            )
            .unwrap()
        };

        // 1. Spawn background task and register a mock spaces stream to it. We don't expect this
        //    stream to receive any key bundles yet as they were added _afterwards_.
        let _task = KeyBundleTask::spawn_with_frequency(
            spaces_manager.clone(),
            egress.handle(),
            Duration::from_millis(300),
        )
        .await;

        let space_id = Topic::random();

        let mut rx = egress
            .register_delivery(space_id, StreamType::Space)
            .unwrap();

        assert_eq!(get_op_count(&store, credentials.verifying_key()).await, 1);

        // 2. Background task is going into next cycle which will cause generation of new key
        //    bundle. We expect all currently active streams (in "live-mode") to be informed about
        //    this update.
        let (operation, _) = rx.next().await.expect("import stream exists");

        let member_msg = match operation
            .header
            .extensions
            .spaces_args(operation.body.as_ref())
            .expect("spaces args in header and body")
        {
            p2panda_spaces::SpacesArgs::Member(member) => member,
            _ => panic!("expected spaces args to be of type 'member'"),
        };
        assert!(member_msg.verify().is_ok());

        let expected_member_msg = spaces_manager.me().await.unwrap().into_valid().unwrap();
        // Compare key-bundles since every member instance will be generated with a new signature
        // and is therefore not equal.
        assert_eq!(expected_member_msg.key_bundle(), member_msg.key_bundle());
        assert_eq!(get_op_count(&store, credentials.verifying_key()).await, 2);
    }
}
