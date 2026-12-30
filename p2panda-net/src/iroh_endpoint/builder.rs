// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashMap;

use iroh::endpoint::EndpointHooks;
use iroh::tls::CaTlsConfig;
use p2panda_core::SigningKey;
use ractor::thread_local::{ThreadLocalActor, ThreadLocalActorSpawner};

use crate::address_book::AddressBook;
use crate::iroh_endpoint::actors::{IrohEndpoint, IrohEndpointArgs};
use crate::iroh_endpoint::api::{Endpoint, EndpointError};
use crate::iroh_endpoint::config::IrohConfig;
use crate::iroh_endpoint::hooks::EndpointHooksList;
use crate::{DEFAULT_NETWORK_ID, NetworkId};

pub struct Builder {
    network_id: Option<NetworkId>,
    signing_key: Option<SigningKey>,
    config: Option<IrohConfig>,
    relays: HashMap<iroh::RelayUrl, iroh::RelayConfig>,
    ca_tls_config: Option<CaTlsConfig>,
    address_book: AddressBook,
    hooks: EndpointHooksList,
}

impl Builder {
    pub fn new(address_book: AddressBook) -> Self {
        Self {
            network_id: None,
            signing_key: None,
            config: None,
            relays: HashMap::new(),
            ca_tls_config: None,
            address_book,
            hooks: EndpointHooksList::new(),
        }
    }

    pub fn network_id(mut self, network_id: NetworkId) -> Self {
        self.network_id = Some(network_id);
        self
    }

    pub fn signing_key(mut self, signing_key: SigningKey) -> Self {
        self.signing_key = Some(signing_key);
        self
    }

    pub fn config(mut self, config: IrohConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Adds iroh relay server to assist in establishing direct connections.
    ///
    /// Multiple relays can be added, iroh will automatically choose a "home relay" based on
    /// latency.
    ///
    /// Relays fullfil multiple functions:
    ///
    /// 1. The relay server helps establish connections by temporarily routing encrypted traffic
    ///    until a direct, P2P connection is feasible. This allows nodes to immediately get
    ///    started, without waiting for holepunching / STUN to complete first.
    /// 2. Handle learning a node's public addresses (via QUIC address discovery), signalling and
    ///    hole-punching to establish direct connections between two nodes. This set of methods is
    ///    also understood as STUN. After this point the relay is not required anymore.
    /// 3. Relayed and encrypted fallback using the server when establishing a direct connection
    ///    failed (TURN).
    ///
    /// If no relay is given other nodes can only connect to us if a directly reachable IP address
    /// is available and known to them.
    pub fn relay_url(self, url: iroh::RelayUrl) -> Self {
        self.relay(iroh::RelayConfig::from(url))
    }

    pub fn relay_url_with_token(self, url: iroh::RelayUrl, token: impl Into<String>) -> Self {
        self.relay(iroh::RelayConfig::from(url).with_auth_token(token))
    }

    /// Adds an iroh relay server with its full configuration: its URL, the port of its QUIC
    /// address discovery (`None` if it serves none), and an optional authorization token.
    ///
    /// A relay given by URL alone is assumed to serve QUIC address discovery on iroh's default
    /// port, and iroh waits for that probe to answer or time out before it picks a home relay.
    pub fn relay(mut self, config: iroh::RelayConfig) -> Self {
        self.relays.insert(config.url.clone(), config);
        self
    }

    /// Sets the certificate authorities trusted for TLS connections to relays, in place of the
    /// system's, for example to trust a relay with a self-signed certificate.
    ///
    /// See iroh's [`CaTlsConfig`] for the options.
    pub fn ca_tls_config(mut self, ca_tls_config: CaTlsConfig) -> Self {
        self.ca_tls_config = Some(ca_tls_config);
        self
    }

    /// Register custom hooks with the endpoint.
    ///
    /// Endpoint hooks intercept the connection establishment process of an iroh `Endpoint`.
    ///
    /// Multiple hooks can be registered with the `Endpoint` and will be called in their order of
    /// registration. If any of the hooks result in a connection rejection, all further processing
    /// is aborted and subsequent hooks will not be called.
    ///
    /// See iroh's [`EndpointHooks`] documentation for further details.
    ///
    /// [`EndpointHooks`]: https://docs.rs/iroh/latest/iroh/endpoint/trait.EndpointHooks.html
    pub fn hooks(mut self, hook: impl EndpointHooks + 'static + Clone) -> Self {
        self.hooks.push(hook);
        self
    }

    pub(crate) fn build_args(self) -> IrohEndpointArgs {
        let network_id = self.network_id.unwrap_or(DEFAULT_NETWORK_ID);
        let signing_key = self.signing_key.unwrap_or_default();
        let config = self.config.unwrap_or_default();

        let relay_map = self.relays.into_values().collect();

        (
            network_id,
            signing_key,
            config,
            relay_map,
            self.ca_tls_config,
            self.address_book,
            self.hooks,
        )
    }

    pub async fn spawn(self) -> Result<Endpoint, EndpointError> {
        let args = self.build_args();

        let (actor_ref, _) = {
            let thread_pool = ThreadLocalActorSpawner::new();
            IrohEndpoint::spawn(None, args.clone(), thread_pool).await?
        };

        Ok(Endpoint::new(Some(actor_ref), args))
    }
}
