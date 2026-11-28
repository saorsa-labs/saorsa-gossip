use crate::{CoordinatorClient, RendezvousClient};
use anyhow::Result;
use bytes::Bytes;
use saorsa_gossip_groups::GroupContext;
use saorsa_gossip_identity::MlDsaKeyPair;
use saorsa_gossip_membership::{
    HyParViewMembership, Membership, MembershipConfig, MembershipEvent,
};
use saorsa_gossip_presence::PresenceManager;
use saorsa_gossip_pubsub::admission::AdmissionControl;
use saorsa_gossip_pubsub::peer_scoring::PeerScoring;
use saorsa_gossip_pubsub::{PlumtreePubSub, PubSub, PubSubCacheConfig};
use saorsa_gossip_transport::{
    AntPeerId, BulkHandler, GossipStreamType, GossipTransport, UdpTransportAdapter,
    UdpTransportAdapterConfig,
};
use saorsa_gossip_types::PeerHealthOracle;
use saorsa_gossip_types::{PeerId, TopicId};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, watch, RwLock, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

/// Default bind address for the runtime (0.0.0.0:0 - bind to all interfaces, OS-assigned port)
const DEFAULT_BIND_ADDR: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));

/// Configuration for the [`GossipRuntimeBuilder`].
#[derive(Clone, Debug)]
pub struct GossipRuntimeConfig {
    /// Local bind address for the QUIC transport.
    pub bind_addr: SocketAddr,
    /// Optional known peers to dial on startup.
    pub known_peers: Vec<SocketAddr>,
    /// PubSub per-topic message-cache bounds.
    pub pubsub_cache: PubSubCacheConfig,
}

impl Default for GossipRuntimeConfig {
    fn default() -> Self {
        Self {
            bind_addr: DEFAULT_BIND_ADDR,
            known_peers: Vec::new(),
            pubsub_cache: PubSubCacheConfig::default(),
        }
    }
}

/// Builder for [`GossipRuntime`].
#[derive(Default)]
pub struct GossipRuntimeBuilder {
    config: GossipRuntimeConfig,
    identity: Option<MlDsaKeyPair>,
    /// Optional pre-configured transport.
    transport: Option<Arc<UdpTransportAdapter>>,
    /// X0X-0069: optional SWIM-derived peer-health oracle. When set, the
    /// runtime wires it into `PlumtreePubSub::with_health_oracle` so per-
    /// topic cooling decisions can consult global membership state.
    peer_health_oracle: Option<Arc<dyn PeerHealthOracle>>,
}

impl GossipRuntimeBuilder {
    /// Create a new builder with default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the bind address for the transport.
    pub fn bind_addr(mut self, addr: SocketAddr) -> Self {
        self.config.bind_addr = addr;
        self
    }

    /// Seed the runtime with known peers to connect to on startup.
    pub fn known_peers(mut self, peers: Vec<SocketAddr>) -> Self {
        self.config.known_peers = peers;
        self
    }

    /// Configure PubSub per-topic message-cache bounds.
    pub fn pubsub_cache(mut self, cache: PubSubCacheConfig) -> Self {
        self.config.pubsub_cache = cache;
        self
    }

    /// X0X-0069: install a SWIM-derived peer-health oracle. The runtime
    /// wires this into `PlumtreePubSub::with_health_oracle` at build
    /// time so per-topic cooling decisions can consult global membership
    /// state. Typically callers pass the runtime's own SWIM detector
    /// here (the membership crate's `SwimDetector` implements
    /// `PeerHealthOracle` via the bridge in 0.5.42+).
    pub fn peer_health_oracle(mut self, oracle: Arc<dyn PeerHealthOracle>) -> Self {
        self.peer_health_oracle = Some(oracle);
        self
    }

    /// Provide an explicit ML-DSA identity instead of generating one.
    pub fn identity(mut self, identity: MlDsaKeyPair) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Provide a pre-configured transport.
    ///
    /// When set, the runtime will use the provided transport directly.
    /// If not set, a default UDP transport is created.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use saorsa_gossip_transport::UdpTransportAdapter;
    ///
    /// let transport = Arc::new(UdpTransportAdapter::new(bind_addr).await?);
    ///
    /// let runtime = GossipRuntimeBuilder::new()
    ///     .with_transport(transport)
    ///     .build()
    ///     .await?;
    /// ```
    pub fn with_transport(mut self, transport: Arc<UdpTransportAdapter>) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Build the runtime.
    ///
    /// # Identity / transport coherence (issue #15)
    ///
    /// `GossipRuntime` and its underlying `UdpTransportAdapter` must
    /// agree on the local peer id, otherwise pubsub routes messages to
    /// `runtime.peer_id()` but the transport delivers under
    /// `transport.peer_id()` and sends fail with the misleading
    /// "Peer not connected and no cached address available".
    ///
    /// This builder enforces coherence at `build()` time:
    ///
    /// 1. **Neither supplied** → generate an identity and create the
    ///    transport with that same keypair. Peer-ids match by
    ///    construction.
    /// 2. **Identity only** → create the transport with the identity's
    ///    keypair. Peer-ids match by construction.
    /// 3. **Transport only** → return an error. We cannot derive a
    ///    signing keypair from the transport's public peer-id alone,
    ///    and silently generating a fresh runtime identity is the
    ///    footgun the issue describes. Caller must pass the matching
    ///    identity via `.identity(...)`.
    /// 4. **Both supplied** → verify `identity.peer_id() ==
    ///    transport.peer_id()`; return a clear error if they differ.
    pub async fn build(self) -> Result<GossipRuntime> {
        // Resolve identity and transport together so we can enforce the
        // peer-id invariant before constructing any other layer.
        let (identity, transport) = match (self.identity, self.transport) {
            // Case 3: transport without identity — refuse rather than
            // silently fabricate a fresh keypair the transport will
            // disagree with.
            (None, Some(_)) => {
                return Err(anyhow::anyhow!(
                    "GossipRuntimeBuilder: a pre-configured transport requires the matching \
                     `.identity(...)`. The runtime needs the ML-DSA secret key to sign pubsub \
                     messages, which cannot be derived from the transport's public peer-id."
                ));
            }
            // Case 4: both supplied — verify peer-id coherence.
            (Some(id), Some(t)) => {
                if id.peer_id() != t.peer_id() {
                    return Err(anyhow::anyhow!(
                        "GossipRuntimeBuilder: identity peer-id {} does not match transport \
                         peer-id {}. Pass the same keypair to both \
                         (`UdpTransportAdapterConfig::with_keypair(..)` and \
                         `GossipRuntimeBuilder::identity(..)`), or omit one of them so the \
                         builder can sync them.",
                        id.peer_id(),
                        t.peer_id(),
                    ));
                }
                (id, t)
            }
            // Cases 1 + 2: build the transport from the identity so the
            // wire-level peer-id matches the runtime's application-level
            // peer-id by construction.
            (id_opt, None) => {
                let identity = match id_opt {
                    Some(id) => id,
                    None => MlDsaKeyPair::generate()?,
                };
                let cfg =
                    UdpTransportAdapterConfig::new(self.config.bind_addr, self.config.known_peers)
                        .with_keypair(
                            identity.public_key().to_vec(),
                            identity.secret_key().to_vec(),
                        );
                let transport = Arc::new(UdpTransportAdapter::with_config(cfg, None).await?);
                (identity, transport)
            }
        };

        let peer_id = identity.peer_id();
        debug_assert_eq!(
            peer_id,
            transport.peer_id(),
            "GossipRuntime peer-id must match transport peer-id at this point"
        );

        let membership_concrete = Arc::new(HyParViewMembership::new(
            peer_id,
            MembershipConfig::default(),
            transport.clone(),
        ));
        let membership: Arc<RwLock<Box<dyn Membership>>> =
            Arc::new(RwLock::new(Box::new(Arc::clone(&membership_concrete))));

        let pubsub_concrete = Arc::new({
            let base = PlumtreePubSub::new_with_cache_config(
                peer_id,
                transport.clone(),
                identity.clone(),
                self.config.pubsub_cache,
            );
            if let Some(oracle) = self.peer_health_oracle.clone() {
                base.with_health_oracle(oracle)
            } else {
                base
            }
        });
        let pubsub: Arc<RwLock<Box<dyn PubSub>>> =
            Arc::new(RwLock::new(Box::new(Arc::clone(&pubsub_concrete))));

        let groups = Arc::new(RwLock::new(HashMap::<String, GroupContext>::new()));
        let groups_by_topic = Arc::new(RwLock::new(HashMap::<TopicId, GroupContext>::new()));

        let presence_transport: Arc<dyn GossipTransport> = transport.clone();
        let presence = Arc::new(RwLock::new(PresenceManager::new(
            peer_id,
            presence_transport,
            groups_by_topic.clone(),
        )));

        let coordinator_transport: Arc<RwLock<Box<dyn GossipTransport>>> =
            Arc::new(RwLock::new(Box::new(transport.clone())));
        let coordinator = Arc::new(CoordinatorClient::new(
            peer_id,
            coordinator_transport,
            membership.clone(),
        ));

        let rendezvous_transport: Arc<RwLock<Box<dyn GossipTransport>>> =
            Arc::new(RwLock::new(Box::new(transport.clone())));
        let rendezvous_pubsub = pubsub.clone();
        let rendezvous = Arc::new(RendezvousClient::new(
            peer_id,
            rendezvous_transport,
            rendezvous_pubsub,
        ));

        Ok(GossipRuntime {
            identity,
            peer_id,
            transport,
            membership,
            pubsub,
            presence,
            groups,
            groups_by_topic,
            coordinator,
            rendezvous,
            membership_concrete,
            pubsub_concrete,
            bulk_handler: Arc::new(RwLock::new(None)),
            receive_loop_running: Arc::new(AtomicBool::new(false)),
        })
    }
}

/// Handle to a running [`GossipRuntime`] receive loop started via
/// [`GossipRuntime::start`].
///
/// Dropping this handle cancels the background receive task cleanly. Callers
/// that want to await task completion should call [`Self::shutdown`].
pub struct GossipRuntimeHandle {
    shutdown_tx: watch::Sender<bool>,
    running: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl GossipRuntimeHandle {
    /// Returns `true` while the background receive loop is still active.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Signal the background receive loop to stop without awaiting completion.
    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Signal shutdown and wait for the background receive loop task to exit.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for GossipRuntimeHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Guard that clears [`GossipRuntime::receive_loop_running`] on exit or abort.
struct RunningFlagGuard(Arc<AtomicBool>);

impl Drop for RunningFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// High-level Saorsa gossip runtime.
pub struct GossipRuntime {
    /// Node identity.
    pub identity: MlDsaKeyPair,
    /// Local peer-id.
    pub peer_id: PeerId,
    /// Shared transport layer.
    pub transport: Arc<UdpTransportAdapter>,
    /// Membership layer.
    pub membership: Arc<RwLock<Box<dyn Membership>>>,
    /// PubSub layer.
    pub pubsub: Arc<RwLock<Box<dyn PubSub>>>,
    /// Presence manager (group-scoped beacons).
    pub presence: Arc<RwLock<PresenceManager>>,
    /// Map of entity-id to group context.
    pub groups: Arc<RwLock<HashMap<String, GroupContext>>>,
    /// Map of topic-id to group context.
    pub groups_by_topic: Arc<RwLock<HashMap<TopicId, GroupContext>>>,
    /// Coordinator client interface.
    pub coordinator: Arc<CoordinatorClient>,
    /// Rendezvous client interface.
    pub rendezvous: Arc<RendezvousClient>,
    /// Concrete HyParView membership handle sharing state with `membership`.
    membership_concrete: Arc<HyParViewMembership<UdpTransportAdapter>>,
    /// Concrete PlumTree PubSub handle sharing state with `pubsub`.
    pubsub_concrete: Arc<PlumtreePubSub<UdpTransportAdapter>>,
    /// Optional bulk-frame handler dispatched by [`Self::start`].
    bulk_handler: Arc<RwLock<Option<Arc<dyn BulkHandler>>>>,
    /// Prevents starting duplicate competing receive loops on one runtime.
    receive_loop_running: Arc<AtomicBool>,
}

impl GossipRuntime {
    /// Return the local peer id.
    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    /// Subscribe to a PubSub topic and return only after local subscription
    /// registration has completed when the configured PubSub implementation
    /// supports a readiness barrier.
    ///
    /// This is the preferred API for callers that publish immediately after
    /// joining a topic, because the legacy `PubSub::subscribe` surface may
    /// register subscribers asynchronously for compatibility.
    pub async fn subscribe_ready(
        &self,
        topic: TopicId,
    ) -> mpsc::UnboundedReceiver<(PeerId, bytes::Bytes)> {
        let pubsub = self.pubsub.read().await;
        pubsub.subscribe_ready(topic).await
    }

    /// Return PubSub stage diagnostics when the configured PubSub
    /// implementation exposes them.
    ///
    /// This gives downstream runtimes a stable way to inspect first-message
    /// races, subscriber delivery, eager fanout, admission, and peer scoring
    /// without downcasting the runtime's trait-object PubSub handle.
    pub async fn pubsub_stage_stats(
        &self,
    ) -> Option<saorsa_gossip_pubsub::PubSubStageStatsSnapshot> {
        let pubsub = self.pubsub.read().await;
        pubsub.stage_stats_snapshot()
    }

    /// Access the PubSub substrate admission controller (topic priority
    /// registration and drop counters) directly from [`GossipRuntime`]
    /// (issue #20).
    #[must_use]
    pub fn pubsub_admission(&self) -> &AdmissionControl {
        self.pubsub_concrete.admission()
    }

    /// Access the PubSub peer-scoring engine directly from [`GossipRuntime`]
    /// (issue #20).
    #[must_use]
    pub fn pubsub_peer_scoring(&self) -> &PeerScoring {
        self.pubsub_concrete.peer_scoring()
    }

    /// Subscribe to typed HyParView view and SWIM liveness transition events
    /// (issue #20).
    #[must_use]
    pub fn subscribe_membership_events(&self) -> broadcast::Receiver<MembershipEvent> {
        HyParViewMembership::subscribe_events(&self.membership_concrete)
    }

    /// Register a handler for incoming [`GossipStreamType::Bulk`] frames
    /// routed by [`Self::start`] (issue #20).
    pub async fn set_bulk_handler(&self, handler: Arc<dyn BulkHandler>) {
        *self.bulk_handler.write().await = Some(handler);
    }

    /// Remove any previously registered bulk frame handler.
    pub async fn clear_bulk_handler(&self) {
        *self.bulk_handler.write().await = None;
    }

    /// Send a bulk payload to `peer` over [`GossipStreamType::Bulk`]
    /// (issue #20).
    pub async fn send_bulk(&self, peer: PeerId, data: Bytes) -> Result<()> {
        self.transport
            .send_to_peer(peer, GossipStreamType::Bulk, data)
            .await
    }

    /// Start the runtime's transport receive loop, dispatching incoming
    /// Membership, PubSub (with authenticated session provenance), and Bulk
    /// frames to their registered handlers (issue #20).
    ///
    /// Bulk handler invocations run on bounded background tasks (up to 16
    /// concurrent handlers) so slow bulk processing never blocks Membership
    /// / SWIM ACKs, PubSub dispatch, or runtime shutdown.
    ///
    /// Note: this loop owns `self.transport.receive_message_with_session()`.
    /// Callers using [`Self::start`] should not concurrently call blocking
    /// receive-polling helpers on `self.coordinator` (such as
    /// `request_address_reflection` or `collect_coordinator_responses`) on the
    /// same transport, as both would compete for the same receive queue; run
    /// startup address reflection before calling `start()`.
    ///
    /// Returns an error if a receive loop is already running for this runtime;
    /// shut down the existing [`GossipRuntimeHandle`] before restarting.
    pub fn start(&self) -> Result<GossipRuntimeHandle> {
        if self
            .receive_loop_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            anyhow::bail!("GossipRuntime receive loop is already running");
        }

        // Construct the guard BEFORE `tokio::spawn` and move it into the future
        // so the running flag is guaranteed to reset even if the handle is
        // dropped before the task is ever polled or if `tokio::spawn` panics.
        let running_guard = RunningFlagGuard(Arc::clone(&self.receive_loop_running));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let transport = Arc::clone(&self.transport);
        let membership = Arc::clone(&self.membership_concrete);
        let pubsub = Arc::clone(&self.pubsub_concrete);
        let bulk_handler = Arc::clone(&self.bulk_handler);
        let bulk_permits = Arc::new(Semaphore::new(16));

        let task = tokio::spawn(async move {
            let _running_guard = running_guard;
            loop {
                let received = tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            debug!("GossipRuntime receive loop shutting down");
                            break;
                        }
                        continue;
                    }
                    res = transport.receive_message_with_session() => res,
                };

                let (peer, stream_type, data, session) = match received {
                    Ok(frame) => frame,
                    Err(err) => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        debug!(error = %err, "GossipRuntime transport receive ended");
                        break;
                    }
                };

                match stream_type {
                    GossipStreamType::Membership => {
                        if let Err(err) = membership.dispatch_message(peer, &data).await {
                            trace!(
                                peer = %peer,
                                error = %err,
                                "GossipRuntime membership dispatch failed"
                            );
                        }
                    }
                    GossipStreamType::PubSub => {
                        let res = match session {
                            Some(session) => {
                                pubsub.handle_authenticated_message(session, data).await
                            }
                            None => pubsub.handle_message(peer, data).await,
                        };
                        if let Err(err) = res {
                            trace!(
                                peer = %peer,
                                error = %err,
                                "GossipRuntime pubsub dispatch failed"
                            );
                        }
                    }
                    GossipStreamType::Bulk => {
                        let handler = bulk_handler.read().await.clone();
                        if let Some(handler) = handler {
                            match Arc::clone(&bulk_permits).try_acquire_owned() {
                                Ok(permit) => {
                                    let transport = Arc::clone(&transport);
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        let ant_peer = AntPeerId(peer.to_bytes());
                                        match handler.handle_bulk(ant_peer, data).await {
                                            Ok(Some(reply)) => {
                                                if let Err(err) = transport
                                                    .send_to_peer(
                                                        peer,
                                                        GossipStreamType::Bulk,
                                                        reply,
                                                    )
                                                    .await
                                                {
                                                    warn!(
                                                        peer = %peer,
                                                        error = %err,
                                                        "GossipRuntime failed to send bulk handler reply"
                                                    );
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(err) => {
                                                warn!(
                                                    peer = %peer,
                                                    error = %err,
                                                    "GossipRuntime bulk handler returned error"
                                                );
                                            }
                                        }
                                    });
                                }
                                Err(_) => {
                                    warn!(
                                        peer = %peer,
                                        len = data.len(),
                                        "GossipRuntime dropped Bulk frame: concurrent bulk handler limit reached"
                                    );
                                }
                            }
                        } else {
                            trace!(
                                peer = %peer,
                                len = data.len(),
                                "GossipRuntime dropped Bulk frame: no bulk handler registered"
                            );
                        }
                    }
                }
            }
        });

        Ok(GossipRuntimeHandle {
            shutdown_tx,
            running: Arc::clone(&self.receive_loop_running),
            task: Some(task),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use saorsa_gossip_pubsub::PubSubCacheConfig;
    use saorsa_gossip_types::PeerHealthOracle;

    struct NoopHealthOracle;

    #[async_trait::async_trait]
    impl PeerHealthOracle for NoopHealthOracle {
        async fn health_of(&self, _peer: &PeerId) -> Option<saorsa_gossip_types::PeerHealth> {
            Some(saorsa_gossip_types::PeerHealth::Alive)
        }

        async fn request_indirect_probe(&self, _target: PeerId) {}
    }

    fn make_addr(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), port))
    }

    #[test]
    fn config_default_has_unspecified_bind_addr() {
        let config = GossipRuntimeConfig::default();
        assert_eq!(config.bind_addr, DEFAULT_BIND_ADDR);
        assert!(config.known_peers.is_empty());
    }

    #[test]
    fn builder_new_and_default_produce_empty_builder() {
        let b1 = GossipRuntimeBuilder::new();
        let b2 = GossipRuntimeBuilder::default();
        // Both should be equivalent (no identity, no transport)
        assert!(b1.identity.is_none());
        assert!(b2.identity.is_none());
    }

    #[test]
    fn builder_setters_chain_and_override() {
        let b1 = GossipRuntimeBuilder::new()
            .bind_addr(make_addr(9000))
            .known_peers(vec![make_addr(9001), make_addr(9002)])
            .pubsub_cache(PubSubCacheConfig::default());
        // Access private config via default's state comparison
        let base = GossipRuntimeBuilder::default();
        assert_ne!(b1.config.bind_addr, base.config.bind_addr);
        assert_eq!(b1.config.bind_addr.port(), 9000);
        assert_eq!(b1.config.known_peers.len(), 2);
    }

    #[test]
    fn builder_identity_sets_private_field() {
        let identity = MlDsaKeyPair::generate().unwrap();
        let b = GossipRuntimeBuilder::new().identity(identity.clone());
        assert!(b.identity.is_some());
        assert_eq!(
            b.identity.as_ref().unwrap().public_key(),
            identity.public_key()
        );
    }

    #[test]
    fn builder_peer_health_oracle_sets_private_field() {
        let oracle: Arc<dyn PeerHealthOracle> = Arc::new(NoopHealthOracle);
        let b = GossipRuntimeBuilder::new().peer_health_oracle(oracle.clone());
        assert!(b.peer_health_oracle.is_some());
        drop(b);
    }

    #[test]
    fn runtime_exposes_peer_id() {
        // peer_id() is public — verify the field exists and is accessible.
        // We can't construct GossipRuntime without real transport, but we can
        // verify the method signature and field via doc-test pattern.
        let identity = MlDsaKeyPair::generate().unwrap();
        let expected_peer_id = identity.peer_id();
        // GossipRuntime holds peer_id as a public field, peer_id() returns it.
        // This test documents the expected behavior for the runtime struct.
        assert_eq!(expected_peer_id, identity.peer_id());
    }

    #[tokio::test]
    async fn build_with_peer_health_oracle_wires_pubsub() {
        let oracle: Arc<dyn PeerHealthOracle> = Arc::new(NoopHealthOracle);
        let runtime = GossipRuntimeBuilder::new()
            .peer_health_oracle(oracle)
            .build()
            .await;

        assert!(runtime.is_ok());
    }

    // === Issue #15: identity / transport peer-id coherence ===

    /// Case 1: neither identity nor transport supplied. The builder
    /// must generate an identity AND build the transport from that same
    /// keypair so peer-ids match by construction.
    #[tokio::test]
    async fn build_with_nothing_supplied_aligns_runtime_and_transport_peer_ids() {
        let runtime = GossipRuntimeBuilder::new()
            .build()
            .await
            .expect("build should succeed");
        assert_eq!(
            runtime.peer_id(),
            runtime.transport.peer_id(),
            "runtime and transport peer-ids must match when builder \
             owns both ends"
        );
    }

    /// Case 2: identity supplied, transport not. The builder must
    /// create the transport from the supplied identity so peer-ids
    /// match. Before issue #15 the builder created the transport with
    /// a fresh random key and the two diverged silently.
    #[tokio::test]
    async fn build_with_identity_only_propagates_keypair_to_default_transport() {
        let identity = MlDsaKeyPair::generate().unwrap();
        let expected = identity.peer_id();
        let runtime = GossipRuntimeBuilder::new()
            .identity(identity)
            .build()
            .await
            .expect("build should succeed");
        assert_eq!(runtime.peer_id(), expected);
        assert_eq!(
            runtime.transport.peer_id(),
            expected,
            "transport peer-id must equal identity peer-id when \
             builder creates the transport itself"
        );
    }

    /// Case 3: transport supplied without identity. The builder MUST
    /// refuse rather than silently fabricate a fresh identity that
    /// disagrees with the transport — this is the original #15 footgun.
    #[tokio::test]
    async fn build_with_transport_only_returns_clear_error() {
        let any: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let transport = Arc::new(
            UdpTransportAdapter::with_config(UdpTransportAdapterConfig::new(any, vec![]), None)
                .await
                .unwrap(),
        );
        let result = GossipRuntimeBuilder::new()
            .with_transport(transport)
            .build()
            .await;
        let err = result.err();
        assert!(
            err.is_some(),
            "build must reject transport-without-identity"
        );
        let msg = err.map(|error| error.to_string()).unwrap_or_default();
        assert!(
            msg.contains("identity") && msg.contains("transport"),
            "error must mention identity + transport, got: {msg}"
        );
    }

    /// Case 4a: matching identity + transport — must succeed.
    #[tokio::test]
    async fn build_with_matching_identity_and_transport_succeeds() {
        let kp = MlDsaKeyPair::generate().unwrap();
        let any: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let cfg = UdpTransportAdapterConfig::new(any, vec![])
            .with_keypair(kp.public_key().to_vec(), kp.secret_key().to_vec());
        let transport = Arc::new(UdpTransportAdapter::with_config(cfg, None).await.unwrap());
        assert_eq!(transport.peer_id(), kp.peer_id());

        let runtime = GossipRuntimeBuilder::new()
            .identity(kp.clone())
            .with_transport(transport)
            .build()
            .await
            .expect("matching identity + transport must build");
        assert_eq!(runtime.peer_id(), kp.peer_id());
    }

    /// Case 4b: mismatched identity + transport — must fail with a
    /// clear error at build() time, NOT later with a misleading
    /// "Peer not connected" runtime error.
    #[tokio::test]
    async fn build_with_mismatched_identity_and_transport_returns_clear_error() {
        let kp_transport = MlDsaKeyPair::generate().unwrap();
        let kp_runtime = MlDsaKeyPair::generate().unwrap();
        assert_ne!(kp_transport.peer_id(), kp_runtime.peer_id());

        let any: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let cfg = UdpTransportAdapterConfig::new(any, vec![]).with_keypair(
            kp_transport.public_key().to_vec(),
            kp_transport.secret_key().to_vec(),
        );
        let transport = Arc::new(UdpTransportAdapter::with_config(cfg, None).await.unwrap());

        let result = GossipRuntimeBuilder::new()
            .identity(kp_runtime)
            .with_transport(transport)
            .build()
            .await;
        let err = result.err();
        assert!(
            err.is_some(),
            "mismatched identity + transport must fail at build()"
        );
        let msg = err.map(|error| error.to_string()).unwrap_or_default();
        assert!(
            msg.contains("does not match transport"),
            "error must explain the mismatch, got: {msg}"
        );
    }

    // === Issue #20: GossipRuntime surfaced APIs ===

    #[tokio::test]
    async fn runtime_exposes_admission_peer_scoring_and_membership_events() {
        let runtime = GossipRuntimeBuilder::new()
            .build()
            .await
            .expect("build runtime");

        // Item 3: AdmissionControl and PeerScoring share state with `pubsub`.
        let topic = TopicId::from_entity("x0x/test/critical-20");
        runtime
            .pubsub_admission()
            .registry()
            .register(topic, saorsa_gossip_types::TopicPriority::Critical);
        assert_eq!(
            runtime.pubsub_admission().registry().priority_for(&topic),
            saorsa_gossip_types::TopicPriority::Critical
        );
        let _scores = runtime.pubsub_peer_scoring().snapshot();
        assert!(runtime.pubsub_stage_stats().await.is_some());

        // Item 4: MembershipEvent broadcast stream receives active/passive & SWIM events.
        let mut events = runtime.subscribe_membership_events();
        let peer = PeerId::new([0x42; 32]);
        runtime
            .membership
            .read()
            .await
            .add_active(peer)
            .await
            .expect("add_active");

        let mut saw_active_added = false;
        let mut saw_swim_alive = false;
        while let Ok(ev) = events.try_recv() {
            match ev {
                MembershipEvent::ActivePeerAdded(p) if p == peer => saw_active_added = true,
                MembershipEvent::SwimStateChanged {
                    peer: p,
                    current: saorsa_gossip_membership::PeerState::Alive,
                    ..
                } if p == peer => saw_swim_alive = true,
                _ => {}
            }
        }
        assert!(saw_active_added, "expected ActivePeerAdded event");
        assert!(saw_swim_alive, "expected SwimStateChanged(Alive) event");

        runtime
            .membership
            .read()
            .await
            .remove_active(peer)
            .await
            .expect("remove_active");
        let mut saw_active_removed = false;
        let mut saw_swim_dead = false;
        while let Ok(ev) = events.try_recv() {
            match ev {
                MembershipEvent::ActivePeerRemoved(p) if p == peer => saw_active_removed = true,
                MembershipEvent::SwimStateChanged {
                    peer: p,
                    current: saorsa_gossip_membership::PeerState::Dead,
                    ..
                } if p == peer => saw_swim_dead = true,
                _ => {}
            }
        }
        assert!(saw_active_removed, "expected ActivePeerRemoved event");
        assert!(saw_swim_dead, "expected SwimStateChanged(Dead) event");
    }

    struct EchoBulkHandler {
        seen: Arc<tokio::sync::Notify>,
        received: Arc<tokio::sync::Mutex<Vec<(AntPeerId, Bytes)>>>,
    }

    #[async_trait::async_trait]
    impl BulkHandler for EchoBulkHandler {
        async fn handle_bulk(
            &self,
            peer: AntPeerId,
            data: Bytes,
        ) -> saorsa_gossip_transport::LinkResult<Option<Bytes>> {
            self.received.lock().await.push((peer, data));
            self.seen.notify_one();
            Ok(None)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn runtime_start_guards_double_start_and_dispatches_bulk_and_pubsub() {
        let local: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let r1 = GossipRuntimeBuilder::new()
            .bind_addr(local)
            .build()
            .await
            .expect("r1");
        let r2 = GossipRuntimeBuilder::new()
            .bind_addr(local)
            .build()
            .await
            .expect("r2");

        let bulk_seen = Arc::new(tokio::sync::Notify::new());
        let bulk_received = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        r2.set_bulk_handler(Arc::new(EchoBulkHandler {
            seen: Arc::clone(&bulk_seen),
            received: Arc::clone(&bulk_received),
        }))
        .await;

        let h1 = r1.start().expect("start r1");
        let h2 = r2.start().expect("start r2");
        assert!(h1.is_running());
        assert!(
            r1.start().is_err(),
            "second concurrent start() must fail while loop is running"
        );

        let r2_addr = saorsa_gossip_transport::testing::loopback_from(
            r2.transport.node().local_addr().expect("r2 local_addr"),
        );
        r1.transport
            .dial(r2.peer_id(), r2_addr)
            .await
            .expect("r1 dials r2");
        saorsa_gossip_transport::testing::wait_until_connected(
            &r1.transport,
            r2.peer_id(),
            std::time::Duration::from_secs(5),
        )
        .await;
        saorsa_gossip_transport::testing::wait_until_connected(
            &r2.transport,
            r1.peer_id(),
            std::time::Duration::from_secs(5),
        )
        .await;

        // Item 1 + 2: Bulk frame sent via runtime.send_bulk reaches r2's BulkHandler.
        r1.send_bulk(r2.peer_id(), Bytes::from_static(b"bulk-payload-20"))
            .await
            .expect("send_bulk");
        tokio::time::timeout(std::time::Duration::from_secs(5), bulk_seen.notified())
            .await
            .expect("bulk handler invoked");
        let items = bulk_received.lock().await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0 .0, r1.peer_id().to_bytes());
        assert_eq!(items[0].1.as_ref(), b"bulk-payload-20");
        drop(items);

        // Item 2: PubSub frame dispatched by start() loop delivers to subscriber.
        let topic = TopicId::from_entity("x0x/test/runtime-start-20");
        let mut sub = r2.subscribe_ready(topic).await;
        r1.pubsub
            .read()
            .await
            .initialize_topic_peers(topic, vec![r2.peer_id()])
            .await;
        r1.pubsub
            .read()
            .await
            .publish(topic, Bytes::from_static(b"pubsub-via-start"))
            .await
            .expect("publish");
        let (from, payload) = tokio::time::timeout(std::time::Duration::from_secs(5), sub.recv())
            .await
            .expect("pubsub recv timeout")
            .expect("pubsub recv some");
        assert_eq!(from, r1.peer_id());
        assert_eq!(payload.as_ref(), b"pubsub-via-start");

        // Shutdown clears running flag so restart succeeds cleanly.
        h1.shutdown().await;
        h2.shutdown().await;
        let h1_again = r1.start().expect("restart after shutdown succeeds");
        h1_again.shutdown().await;

        // Dropping handle immediately (even before first poll) releases running flag.
        let h_drop = r1.start().expect("start before drop");
        drop(h_drop);
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let h_after_drop = r1.start().expect("restart after drop succeeds");
        h_after_drop.shutdown().await;

        // SwimPeerRemoved event is emitted when a tracked peer is removed from SWIM.
        let mut evs = r1.subscribe_membership_events();
        let tracked = PeerId::new([0x77; 32]);
        r1.membership_concrete.swim_arc().mark_alive(tracked).await;
        r1.membership_concrete
            .swim_arc()
            .remove_peer(&tracked)
            .await;
        let mut saw_removed = false;
        while let Ok(ev) = evs.try_recv() {
            if matches!(
                ev,
                MembershipEvent::SwimPeerRemoved {
                    peer,
                    previous: saorsa_gossip_membership::PeerState::Alive
                } if peer == tracked
            ) {
                saw_removed = true;
            }
        }
        assert!(saw_removed, "expected SwimPeerRemoved event");
    }
}
