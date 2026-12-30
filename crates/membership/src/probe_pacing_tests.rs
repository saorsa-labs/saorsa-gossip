//! Direct-probe pacing (ant-quic#436), on a paused Tokio clock.
//!
//! The probe and suspect timeouts read the std clock, which a paused Tokio
//! clock does not move. `Net::step` therefore backdates those timestamps by the
//! time that it advances, so every SWIM timer sees the same virtual time.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use bytes::Bytes;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};

const LOCAL: PeerId = PeerId::new([0; 32]);
/// The peer whose direct path fails.
const TARGET: PeerId = PeerId::new([1; 32]);
/// A peer with a working path to both.
const HELPER: PeerId = PeerId::new([2; 32]);
/// A second peer whose direct path fails in multi-path tests.
const TARGET_2: PeerId = PeerId::new([3; 32]);
/// A third peer whose direct path fails in staggered multi-path tests.
const TARGET_3: PeerId = PeerId::new([4; 32]);
/// A second healthy helper in multi-path tests.
const HELPER_2: PeerId = PeerId::new([5; 32]);
const STEP_MS: u64 = 100;

struct RecordingTransport {
    local: PeerId,
    sent: RwLock<Vec<(PeerId, MembershipProtocolMessage)>>,
    /// Generation of the connection to `TARGET`; 0 if the transport cannot tell.
    generation: AtomicU64,
}

impl RecordingTransport {
    fn new(local: PeerId) -> Arc<Self> {
        Arc::new(Self {
            local,
            sent: RwLock::default(),
            generation: AtomicU64::new(0),
        })
    }
}

#[async_trait::async_trait]
impl GossipTransport for RecordingTransport {
    async fn dial(&self, _peer: PeerId, _addr: SocketAddr) -> Result<()> {
        Ok(())
    }
    async fn dial_bootstrap(&self, _addr: SocketAddr) -> Result<PeerId> {
        Err(anyhow!("no bootstrap configured"))
    }
    async fn listen(&self, _bind: SocketAddr) -> Result<()> {
        Ok(())
    }
    async fn close(&self) -> Result<()> {
        Ok(())
    }
    async fn send_to_peer(
        &self,
        peer: PeerId,
        _stream: GossipStreamType,
        data: Bytes,
    ) -> Result<()> {
        let message = postcard::from_bytes(&data)?;
        self.sent.write().await.push((peer, message));
        Ok(())
    }
    async fn receive_message(&self) -> Result<(PeerId, GossipStreamType, Bytes)> {
        Err(anyhow!("no receive queue"))
    }
    fn authenticated_session(&self, peer: PeerId) -> Option<AuthenticatedSession> {
        let generation = self.generation.load(Ordering::Relaxed);
        (peer == TARGET && generation != 0).then_some(AuthenticatedSession { peer, generation })
    }
    fn local_peer_id(&self) -> PeerId {
        self.local
    }
}

fn detector(transport: &Arc<RecordingTransport>) -> SwimDetector<RecordingTransport> {
    SwimDetector::new(
        transport.local,
        SWIM_PROBE_INTERVAL_SECS,
        SWIM_SUSPECT_TIMEOUT_SECS,
        SWIM_PROBE_FANOUT,
        transport.clone(),
    )
}

/// Move the std-clock timestamps of `swim` one step into the past.
async fn backdate(swim: &SwimDetector<RecordingTransport>) {
    let step = Duration::from_millis(STEP_MS);
    for sent in swim.pending_probes.write().await.values_mut() {
        *sent = sent.checked_sub(step).unwrap();
    }
    for requested in swim.pending_indirect_probes.write().await.values_mut() {
        *requested = requested.checked_sub(step).unwrap();
    }
    for entry in swim.states.write().await.values_mut() {
        entry.last_update = entry.last_update.checked_sub(step).unwrap();
    }
}

/// Advance the Tokio clock one step and run the timers that expire.
async fn advance() {
    time::advance(Duration::from_millis(STEP_MS)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// One detector and the simulated answers of its peers.
struct Net {
    transport: Arc<RecordingTransport>,
    swim: SwimDetector<RecordingTransport>,
    now_ms: u64,
    direct_path_up: bool,
    /// Additional peers (beyond `TARGET` when `!direct_path_up`) whose direct
    /// path drops all outbound SWIM traffic from `LOCAL`.
    dead_direct_paths: HashSet<PeerId>,
    target_up: bool,
    /// Whether healthy helpers answer a `PingReq` for a live target.
    helper_answers: bool,
    /// Requesters that got an `AckResponse` from this node.
    ack_responses: Vec<PeerId>,
    /// Every SWIM message sent by this node: `(virtual_ms, destination, message)`.
    sends: Vec<(u64, PeerId, SwimMessage)>,
    /// Virtual times of the pings to the target, and of the requests for it.
    pings: Vec<u64>,
    ping_reqs: Vec<u64>,
    /// Virtual times at which the target was not seen alive.
    not_alive: Vec<(u64, Option<PeerState>)>,
}

impl Net {
    async fn new(peers: &[PeerId]) -> Self {
        let transport = RecordingTransport::new(LOCAL);
        let swim = detector(&transport);
        for peer in peers {
            swim.mark_alive(*peer).await;
        }
        // Start the background timers at virtual time zero.
        tokio::task::yield_now().await;
        Self {
            transport,
            swim,
            now_ms: 0,
            direct_path_up: true,
            dead_direct_paths: HashSet::new(),
            target_up: true,
            helper_answers: true,
            ack_responses: Vec::new(),
            sends: Vec::new(),
            pings: Vec::new(),
            ping_reqs: Vec::new(),
            not_alive: Vec::new(),
        }
    }

    fn is_direct_path_dead(&self, peer: PeerId) -> bool {
        (peer == TARGET && !self.direct_path_up) || self.dead_direct_paths.contains(&peer)
    }

    /// Virtual times of every SWIM message (of any kind) sent directly to `peer`.
    fn sends_to(&self, peer: PeerId) -> Vec<u64> {
        self.sends
            .iter()
            .filter(|(_, dst, _)| *dst == peer)
            .map(|(at, _, _)| *at)
            .collect()
    }

    /// Virtual times of `Ping` messages sent directly to `peer`.
    fn pings_to(&self, peer: PeerId) -> Vec<u64> {
        self.sends
            .iter()
            .filter(|(_, dst, msg)| *dst == peer && matches!(msg, SwimMessage::Ping))
            .map(|(at, _, _)| *at)
            .collect()
    }

    /// Virtual times of `PingReq` messages sent directly to `peer`.
    fn ping_reqs_to(&self, peer: PeerId) -> Vec<u64> {
        self.sends
            .iter()
            .filter(|(_, dst, msg)| *dst == peer && matches!(msg, SwimMessage::PingReq { .. }))
            .map(|(at, _, _)| *at)
            .collect()
    }

    /// `(virtual_ms, helper_destination)` of every `PingReq` asking about `target`.
    fn ping_reqs_for(&self, target: PeerId) -> Vec<(u64, PeerId)> {
        self.sends
            .iter()
            .filter_map(|(at, dst, msg)| match msg {
                SwimMessage::PingReq { target: t, .. } if *t == target => Some((*at, *dst)),
                _ => None,
            })
            .collect()
    }

    async fn step(&mut self) {
        backdate(&self.swim).await;
        advance().await;
        self.now_ms += STEP_MS;

        let sent = std::mem::take(&mut *self.transport.sent.write().await);
        for (peer, message) in sent {
            let MembershipProtocolMessage::Swim(swim_msg) = message else {
                continue;
            };
            self.sends.push((self.now_ms, peer, swim_msg.clone()));
            match swim_msg {
                SwimMessage::Ping => {
                    if peer == TARGET {
                        self.pings.push(self.now_ms);
                    }
                    let peer_up = peer != TARGET || self.target_up;
                    if !self.is_direct_path_dead(peer) && peer_up {
                        self.swim.handle_ack(peer).await.unwrap();
                    }
                }
                SwimMessage::PingReq { target, .. } => {
                    if target == TARGET {
                        self.ping_reqs.push(self.now_ms);
                    }
                    // A PingReq only reaches a helper whose direct path from LOCAL is up.
                    let target_up = target != TARGET || self.target_up;
                    if !self.is_direct_path_dead(peer) && target_up && self.helper_answers {
                        self.swim.handle_ack_response(target).await.unwrap();
                    }
                }
                SwimMessage::AckResponse { .. } => {
                    self.ack_responses.push(peer);
                }
                SwimMessage::Ack => {}
            }
        }
        let state = self.swim.get_state(&TARGET).await;
        if state != Some(PeerState::Alive) {
            self.not_alive.push((self.now_ms, state));
        }
    }

    async fn run_until(&mut self, end_ms: u64) {
        while self.now_ms < end_ms {
            self.step().await;
        }
    }
}

/// When ant-quic would fail over on a dead path that carries only `pings`: the
/// third consecutive PTO. Each send, and each PTO's own probe packet, restarts
/// the timer at `base_pto * 2^pto_count` (`pto_time_and_space`,
/// `on_loss_detection_timeout`).
fn failover_after(pings: &[u64], base_pto: u64, end: u64) -> Option<u64> {
    let first = *pings.first()?;
    let mut pings = pings.iter().copied().peekable();
    let mut last_sent = pings.next()?;
    let mut pto_count = 0;
    while last_sent < end {
        let expiry = last_sent + (base_pto << pto_count);
        if let Some(ping) = pings.next_if(|ping| *ping <= expiry) {
            last_sent = ping;
            continue;
        }
        pto_count += 1;
        if pto_count == 3 {
            return Some(expiry - first);
        }
        last_sent = expiry;
    }
    None
}

#[tokio::test(start_paused = true)]
async fn dead_direct_path_is_left_quiet_for_loss_detection() {
    let mut net = Net::new(&[TARGET, HELPER]).await;
    net.direct_path_up = false;
    let mut events = net.swim.subscribe_events();
    net.run_until(60_000).await;

    let (mut suspected, mut dead) = (0, 0);
    while let Ok(event) = events.try_recv() {
        if let MembershipEvent::SwimStateChanged { peer, current, .. } = event {
            suspected += u32::from(peer == TARGET && current == PeerState::Suspect);
            dead += u32::from(peer == TARGET && current == PeerState::Dead);
        }
    }
    let failover = [300, 500, 1024].map(|pto| (pto, failover_after(&net.pings, pto, 60_000)));
    println!(
        "direct pings in 60 s: {} at {:?}",
        net.pings.len(),
        net.pings
    );
    println!("modelled failover (base PTO, after first lost ping) ms: {failover:?}");
    println!("suspected {suspected} times, dead {dead} times");

    assert_eq!(net.pings, [1_000, 5_000, 13_000, 29_000, 45_000]);
    // Within the 12 s that ant-quic gives an acknowledged send.
    for (pto, after) in failover {
        assert!(
            after.is_some_and(|ms| ms < 12_000),
            "base PTO {pto} ms: failover after {after:?}"
        );
    }
    // Indirect probes fill the gaps. Only the direct probes can raise a
    // suspicion, and the helper's answer clears it.
    assert!(net.ping_reqs.len() >= 59, "{:?}", net.ping_reqs);
    assert!(net.ping_reqs_to(TARGET).is_empty());
    assert!(net
        .ping_reqs_for(TARGET)
        .iter()
        .all(|(_, dst)| *dst == HELPER));
    assert_eq!(net.sends_to(TARGET), net.pings);
    assert_eq!((suspected, dead), (5, 0));
}

#[tokio::test(start_paused = true)]
async fn healthy_peer_is_probed_every_period() {
    let mut net = Net::new(&[TARGET, HELPER]).await;
    net.run_until(10_000).await;

    let expected: Vec<u64> = (1..=10).map(|s| s * 1_000).collect();
    assert_eq!(net.pings, expected);
    assert!(net.ping_reqs.is_empty());
}

#[tokio::test(start_paused = true)]
async fn direct_ack_restores_normal_probing() {
    let mut net = Net::new(&[TARGET, HELPER]).await;
    net.direct_path_up = false;
    net.run_until(6_000).await;
    assert_eq!(net.pings, [1_000, 5_000]);

    // An indirect ack and a ping from the peer do not prove the direct path.
    net.swim.handle_ack_response(TARGET).await.unwrap();
    net.swim.handle_ping(TARGET).await.unwrap();
    net.run_until(8_000).await;
    assert_eq!(net.pings, [1_000, 5_000]);

    // The late ack of an earlier ping does, as after a relay failover.
    net.direct_path_up = true;
    net.swim.handle_ack(TARGET).await.unwrap();
    net.run_until(11_000).await;
    assert_eq!(net.pings, [1_000, 5_000, 9_000, 10_000, 11_000]);
}

#[tokio::test(start_paused = true)]
async fn backed_off_probe_finds_a_recovered_path() {
    let mut net = Net::new(&[TARGET, HELPER]).await;
    net.direct_path_up = false;
    net.run_until(6_000).await;
    net.direct_path_up = true;
    net.run_until(15_000).await;
    assert_eq!(net.pings, [1_000, 5_000, 13_000, 14_000, 15_000]);
}

/// Death during the longest quiet period is found as fast as on a peer that is
/// pinged every second.
#[tokio::test(start_paused = true)]
async fn death_in_a_quiet_period_is_detected_on_time() {
    let mut detected = Vec::new();
    for direct_path_up in [true, false] {
        let mut net = Net::new(&[TARGET, HELPER]).await;
        net.direct_path_up = direct_path_up;
        net.run_until(30_300).await;
        net.target_up = false;
        net.not_alive.clear();
        net.run_until(38_000).await;
        let first = |wanted| {
            net.not_alive
                .iter()
                .find(|(_, state)| *state == Some(wanted))
                .map(|(at, _)| at - 30_300)
        };
        detected.push((first(PeerState::Suspect), first(PeerState::Dead)));
    }
    println!("death -> (suspect, dead) ms, [healthy path, quiet path]: {detected:?}");
    assert!(detected[0].1.is_some());
    assert_eq!(detected[0], detected[1]);
}

/// Without a helper, only a direct ping can detect a failure. It must not wait
/// for the quiet period, and it does not repeat on a dead path.
#[tokio::test(start_paused = true)]
async fn without_helpers_detection_is_not_delayed() {
    let mut net = Net::new(&[TARGET]).await;
    net.direct_path_up = false;
    net.run_until(2_500).await;
    // A last ping from the peer, which then dies.
    net.swim.handle_ping(TARGET).await.unwrap();
    net.not_alive.clear();
    net.run_until(20_000).await;

    assert_eq!(net.pings, [1_000, 3_000]);
    let dead = net
        .not_alive
        .iter()
        .find(|(_, state)| *state == Some(PeerState::Dead));
    assert!(dead.is_some_and(|(at, _)| *at <= 7_000), "{dead:?}");
}

/// A node with a failing path to the target does not ping it for others,
/// apart from one retry; a node with a working path always does.
#[tokio::test(start_paused = true)]
async fn ping_requests_respect_the_quiet_period() {
    for (direct_path_up, expected) in [(false, 1), (true, 20)] {
        let mut net = Net::new(&[TARGET]).await;
        net.direct_path_up = direct_path_up;
        net.run_until(1_900).await;
        let own = net.pings.len();
        for _ in 0..20 {
            net.swim.handle_ping_req(HELPER, TARGET).await.unwrap();
            net.step().await;
        }
        // The node's own probes are skipped while a requested ping is in flight.
        assert_eq!(net.pings.len() - own, expected);
    }
}

/// Requests that arrive within the 500 ms of an unanswered ping share it, also
/// if the ping was itself sent for a request. Its ack answers all of them.
#[tokio::test(start_paused = true)]
async fn ping_requests_share_the_ping_in_flight() {
    let requesters: Vec<PeerId> = (10..14).map(|id| PeerId::new([id; 32])).collect();
    // With the node's own probe at 1 s in flight, and with no ping before.
    for start_ms in [1_000, 200] {
        for answered in [false, true] {
            let mut net = Net::new(&[TARGET, HELPER]).await;
            net.direct_path_up = false;
            net.run_until(start_ms).await;
            let mut sent_at = Vec::new();
            for requester in &requesters {
                net.swim.handle_ping_req(*requester, TARGET).await.unwrap();
                let before = net.pings.len();
                net.step().await;
                sent_at.push(net.pings.len() - before);
            }
            println!("start {start_ms} ms: pings {:?}", net.pings);
            assert_eq!(net.pings.len(), 1, "{sent_at:?}");

            if answered {
                net.swim.handle_ack(TARGET).await.unwrap();
                net.step().await;
                net.ack_responses.sort_by_key(|peer| *peer.as_bytes());
                assert_eq!(net.ack_responses, requesters);
            } else {
                // One retry, then the full quiet period.
                net.run_until(start_ms + 600).await;
                for _ in 0..70 {
                    net.swim.handle_ping_req(HELPER, TARGET).await.unwrap();
                    net.step().await;
                }
                assert_eq!(net.pings.len(), 2, "{:?}", net.pings);
                assert!(net.ack_responses.is_empty());
            }
        }
    }
}

/// If no helper answers and the peer's own pings keep it alive, each quiet
/// period has one direct recheck, and loss detection still has time to run.
#[tokio::test(start_paused = true)]
async fn rechecks_do_not_keep_a_dead_path_busy() {
    let mut net = Net::new(&[TARGET, HELPER]).await;
    net.direct_path_up = false;
    net.helper_answers = false;
    while net.now_ms < 60_000 {
        if net.now_ms % 1_000 == 900 {
            net.swim.handle_ping(TARGET).await.unwrap();
        }
        net.step().await;
    }
    let failover = [300, 500, 1024].map(|pto| (pto, failover_after(&net.pings, pto, 60_000)));
    println!("direct pings in 60 s: {:?}", net.pings);
    println!("modelled failover ms: {failover:?}");
    assert!(net.pings.len() <= 8, "{:?}", net.pings);
    for (pto, after) in failover {
        assert!(
            after.is_some_and(|ms| ms < 12_000),
            "base PTO {pto} ms: failover after {after:?}"
        );
    }
}

/// A connection that is replaced while an indirect probe is pending starts with
/// the first quiet period, not with the backoff of the old connection.
#[tokio::test(start_paused = true)]
async fn recheck_on_a_new_connection_starts_a_new_backoff() {
    let mut net = Net::new(&[TARGET, HELPER]).await;
    net.direct_path_up = false;
    net.helper_answers = false;
    net.transport.generation.store(1, Ordering::Relaxed);
    while net.now_ms < 8_000 {
        if net.now_ms == 2_200 {
            net.transport.generation.store(2, Ordering::Relaxed);
        }
        if net.now_ms % 1_000 == 900 {
            net.swim.handle_ping(TARGET).await.unwrap();
        }
        net.step().await;
    }
    assert_eq!(net.pings, [1_000, 2_500, 7_000]);
}

/// Two real detectors that both lose the target at 0.9 s. The target returns at
/// 3 s, announces itself with one ping to each, and then only answers pings.
struct Restart {
    /// Virtual ms after the return during which a node did not see it alive.
    not_alive_ms: [u64; 2],
    seen_dead: bool,
    /// Pings that both nodes sent to the target during the outage.
    pings_while_down: usize,
}

async fn restart_target(new_generation: u64) -> Restart {
    const RETURN_MS: u64 = 3_000;
    let nodes = [LOCAL, HELPER].map(|id| {
        let transport = RecordingTransport::new(id);
        transport
            .generation
            .store(new_generation.min(1), Ordering::Relaxed);
        let swim = detector(&transport);
        (transport, swim)
    });
    for (transport, swim) in &nodes {
        for peer in [LOCAL, HELPER, TARGET] {
            if peer != transport.local {
                swim.mark_alive(peer).await;
            }
        }
    }
    tokio::task::yield_now().await;

    let mut result = Restart {
        not_alive_ms: [0; 2],
        seen_dead: false,
        pings_while_down: 0,
    };
    let mut now_ms = 0;
    while now_ms < 30_000 {
        for (_, swim) in &nodes {
            backdate(swim).await;
        }
        advance().await;
        now_ms += STEP_MS;
        if now_ms == RETURN_MS {
            for (transport, swim) in &nodes {
                transport
                    .generation
                    .store(new_generation, Ordering::Relaxed);
                swim.handle_ping(TARGET).await.unwrap();
            }
        }
        // Deliver messages, and the answers to them, until none is left.
        loop {
            let mut delivered = false;
            for (index, (transport, swim)) in nodes.iter().enumerate() {
                let peer_swim = &nodes[1 - index].1;
                let sent = std::mem::take(&mut *transport.sent.write().await);
                for (to, message) in sent {
                    delivered = true;
                    let MembershipProtocolMessage::Swim(message) = message else {
                        continue;
                    };
                    if to == TARGET {
                        if matches!(message, SwimMessage::Ping) {
                            if now_ms >= RETURN_MS {
                                swim.handle_ack(TARGET).await.unwrap();
                            } else {
                                result.pings_while_down += 1;
                            }
                        }
                        continue;
                    }
                    match message {
                        SwimMessage::Ping => peer_swim.handle_ping(transport.local).await,
                        SwimMessage::Ack => peer_swim.handle_ack(transport.local).await,
                        SwimMessage::PingReq { target, requester } => {
                            peer_swim.handle_ping_req(requester, target).await
                        }
                        SwimMessage::AckResponse { target, .. } => {
                            peer_swim.handle_ack_response(target).await
                        }
                    }
                    .unwrap();
                }
            }
            if !delivered {
                break;
            }
        }
        if now_ms >= RETURN_MS {
            for (index, (_, swim)) in nodes.iter().enumerate() {
                let state = swim.get_state(&TARGET).await;
                if state != Some(PeerState::Alive) {
                    result.not_alive_ms[index] += STEP_MS;
                }
                result.seen_dead |= state == Some(PeerState::Dead);
            }
        }
    }
    println!(
        "new generation {new_generation}: not alive after return {:?} ms, dead {}, {} pings while down",
        result.not_alive_ms, result.seen_dead, result.pings_while_down
    );
    result
}

/// The unanswered pings of the old connection do not pace the new one.
#[tokio::test(start_paused = true)]
async fn restarted_peer_on_a_new_connection_stays_alive() {
    let result = restart_target(2).await;
    assert!(result.pings_while_down >= 2);
    assert_eq!(result.not_alive_ms, [0, 0]);
}

/// If the transport cannot report the new connection and no late ack arrives,
/// the recheck ends the false suspicion instead of the quiet period.
#[tokio::test(start_paused = true)]
async fn recheck_recovers_a_returned_peer_without_a_late_ack() {
    let result = restart_target(0).await;
    assert!(result.pings_while_down >= 2);
    assert!(!result.seen_dead);
    assert!(result.not_alive_ms.iter().all(|ms| *ms <= STEP_MS));
}

/// With two dead direct paths and one healthy helper (NAT-rebind shape from
/// ant-quic#436), neither dead-path peer is chosen as an indirect helper for
/// the other. No SWIM message of any kind goes on a quiet path, so PTO
/// failover completes on both paths.
#[tokio::test(start_paused = true)]
async fn multiple_dead_direct_paths_do_not_receive_ping_reqs() {
    let mut net = Net::new(&[TARGET, TARGET_2, HELPER]).await;
    net.dead_direct_paths.insert(TARGET);
    net.dead_direct_paths.insert(TARGET_2);
    let mut events = net.swim.subscribe_events();
    net.run_until(60_000).await;

    let mut dead = 0u32;
    let mut suspected = [0u32; 2];
    while let Ok(event) = events.try_recv() {
        if let MembershipEvent::SwimStateChanged { peer, current, .. } = event {
            if current == PeerState::Dead && (peer == TARGET || peer == TARGET_2) {
                dead += 1;
            }
            if current == PeerState::Suspect {
                if peer == TARGET {
                    suspected[0] += 1;
                } else if peer == TARGET_2 {
                    suspected[1] += 1;
                }
            }
        }
    }

    for (label, peer) in [("T1", TARGET), ("T2", TARGET_2)] {
        let all_sends = net.sends_to(peer);
        let pings = net.pings_to(peer);
        let ping_reqs_to_peer = net.ping_reqs_to(peer);
        let reqs_for_peer = net.ping_reqs_for(peer);
        let failover = [300, 500, 1024].map(|pto| (pto, failover_after(&all_sends, pto, 60_000)));
        println!(
            "{label}: total SWIM sends={}, pings={}, ping_reqs_to_peer={}, failover={failover:?}",
            all_sends.len(),
            pings.len(),
            ping_reqs_to_peer.len()
        );
        assert!(
            ping_reqs_to_peer.is_empty(),
            "{label} received PingReqs on its quiet path at {ping_reqs_to_peer:?}"
        );
        assert_eq!(all_sends, [1_000, 5_000, 13_000, 29_000, 45_000]);
        assert_eq!(pings, [1_000, 5_000, 13_000, 29_000, 45_000]);
        assert!(
            reqs_for_peer.len() >= 59,
            "{label}: expected >= 59 PingReqs via HELPER, got {}",
            reqs_for_peer.len()
        );
        assert!(
            reqs_for_peer.iter().all(|(_, dst)| *dst == HELPER),
            "{label}: PingReq sent to non-helper destination: {:?}",
            reqs_for_peer
                .iter()
                .filter(|(_, dst)| *dst != HELPER)
                .collect::<Vec<_>>()
        );
        for (pto, after) in failover {
            assert!(
                after.is_some_and(|ms| ms < 12_000),
                "{label} base PTO {pto} ms: failover after {after:?}"
            );
        }
    }
    assert_eq!((suspected, dead), ([5, 5], 0));
}

/// Once a previously failing peer answers a direct probe again, it becomes
/// eligible as an indirect helper for other quiet peers.
#[tokio::test(start_paused = true)]
async fn recovered_peer_becomes_eligible_as_indirect_helper_again() {
    let mut net = Net::new(&[TARGET, TARGET_2, HELPER]).await;
    net.dead_direct_paths.insert(TARGET);
    net.dead_direct_paths.insert(TARGET_2);
    net.run_until(6_000).await;
    assert!(net.ping_reqs_to(TARGET).is_empty());
    assert!(net.ping_reqs_to(TARGET_2).is_empty());

    // TARGET_2's direct path recovers; its next backed-off direct probe at 13 s
    // is answered, restoring it as a helper for TARGET.
    net.dead_direct_paths.remove(&TARGET_2);
    net.run_until(20_000).await;

    let reqs_to_t2_before: Vec<u64> = net
        .ping_reqs_to(TARGET_2)
        .into_iter()
        .filter(|&at| at < 13_000)
        .collect();
    let reqs_to_t2_after: Vec<u64> = net
        .ping_reqs_to(TARGET_2)
        .into_iter()
        .filter(|&at| at > 13_000)
        .collect();
    assert!(
        reqs_to_t2_before.is_empty(),
        "TARGET_2 should not be picked before recovering: {reqs_to_t2_before:?}"
    );
    assert!(
        !reqs_to_t2_after.is_empty(),
        "TARGET_2 should be picked as a helper once its direct path recovers"
    );
    assert!(net.ping_reqs_to(TARGET).is_empty());
}

/// In a larger mesh (5 peers, fanout 3) where dead-path peers are probed on
/// staggered ticks and a quiet period can end before the peer is picked for its
/// next direct probe, dead-path peers still receive no PingReqs after their
/// first direct probe times out.
#[tokio::test(start_paused = true)]
async fn staggered_dead_paths_stay_quiet_across_quiet_period_boundary() {
    let dead_peers = [TARGET, TARGET_2, TARGET_3];
    let helpers = [HELPER, HELPER_2];
    let mut net = Net::new(&[TARGET, TARGET_2, TARGET_3, HELPER, HELPER_2]).await;
    for peer in dead_peers {
        net.dead_direct_paths.insert(peer);
    }
    let mut events = net.swim.subscribe_events();
    net.run_until(60_000).await;

    while let Ok(event) = events.try_recv() {
        if let MembershipEvent::SwimStateChanged { peer, current, .. } = event {
            assert_ne!(
                current,
                PeerState::Dead,
                "peer {peer} should stay alive via healthy helpers"
            );
        }
    }

    for peer in dead_peers {
        let pings = net.pings_to(peer);
        let first_ping = *pings
            .first()
            .expect("each dead-path peer should be probed directly at least once");
        let late_ping_reqs: Vec<u64> = net
            .ping_reqs_to(peer)
            .into_iter()
            .filter(|&at| at >= first_ping + SWIM_ACK_TIMEOUT_MS)
            .collect();
        assert!(
            late_ping_reqs.is_empty(),
            "peer {peer:?} got PingReqs after its first probe timed out at {first_ping} ms: {late_ping_reqs:?}"
        );
        // From the first direct probe onward, every send on this path must
        // leave enough quiet time for three PTOs.
        let sends_from_first_ping: Vec<u64> = net
            .sends_to(peer)
            .into_iter()
            .filter(|&at| at >= first_ping)
            .collect();
        for pto in [300, 500, 1024] {
            let after = failover_after(&sends_from_first_ping, pto, 60_000);
            assert!(
                after.is_some_and(|ms| ms < 12_000),
                "peer {peer:?}, base PTO {pto} ms: failover after {after:?}, sends={sends_from_first_ping:?}"
            );
        }
        // Every PingReq about this peer after all dead paths have timed out
        // must go only to healthy helpers.
        let reqs = net.ping_reqs_for(peer);
        assert!(
            reqs.iter().any(|(_, dst)| helpers.contains(dst)),
            "healthy helpers should receive PingReqs for {peer:?}"
        );
    }
}

/// When every peer's direct path is dead (no healthy helper), timing out on one
/// peer does not send a PingReq on the other peer's dead path.
#[tokio::test(start_paused = true)]
async fn all_direct_paths_dead_sends_no_ping_reqs_on_timeout() {
    let mut net = Net::new(&[TARGET, TARGET_2]).await;
    net.dead_direct_paths.insert(TARGET);
    net.dead_direct_paths.insert(TARGET_2);
    net.run_until(10_000).await;

    for peer in [TARGET, TARGET_2] {
        assert!(
            net.ping_reqs_to(peer).is_empty(),
            "peer {peer:?} received PingReqs at {:?}",
            net.ping_reqs_to(peer)
        );
        assert_eq!(net.sends_to(peer), [1_000]);
        assert_eq!(net.swim.get_state(&peer).await, Some(PeerState::Dead));
    }
}
