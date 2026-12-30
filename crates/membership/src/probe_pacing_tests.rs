//! Direct-probe pacing (ant-quic#436), on a paused Tokio clock.
//!
//! The probe and suspect timeouts read the std clock, which a paused Tokio
//! clock does not move. `Net::step` therefore backdates those timestamps by the
//! time that it advances, so every SWIM timer sees the same virtual time.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use bytes::Bytes;
use std::net::SocketAddr;

const LOCAL: PeerId = PeerId::new([0; 32]);
/// The peer whose direct path fails.
const TARGET: PeerId = PeerId::new([1; 32]);
/// A peer with a working path to both.
const HELPER: PeerId = PeerId::new([2; 32]);
const STEP_MS: u64 = 100;

#[derive(Default)]
struct RecordingTransport {
    sent: RwLock<Vec<(PeerId, MembershipProtocolMessage)>>,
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
    fn local_peer_id(&self) -> PeerId {
        LOCAL
    }
}

/// One detector and the simulated answers of its peers.
struct Net {
    transport: Arc<RecordingTransport>,
    swim: SwimDetector<RecordingTransport>,
    now_ms: u64,
    direct_path_up: bool,
    target_up: bool,
    /// Virtual times of the pings to the target, and of the requests for it.
    pings: Vec<u64>,
    ping_reqs: Vec<u64>,
    /// Virtual times at which the target was not seen alive.
    not_alive: Vec<(u64, Option<PeerState>)>,
}

impl Net {
    async fn new(peers: &[PeerId]) -> Self {
        let transport = Arc::new(RecordingTransport::default());
        let swim = SwimDetector::new(
            LOCAL,
            SWIM_PROBE_INTERVAL_SECS,
            SWIM_SUSPECT_TIMEOUT_SECS,
            SWIM_PROBE_FANOUT,
            transport.clone(),
        );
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
            target_up: true,
            pings: Vec::new(),
            ping_reqs: Vec::new(),
            not_alive: Vec::new(),
        }
    }

    async fn step(&mut self) {
        let step = Duration::from_millis(STEP_MS);
        for sent in self.swim.pending_probes.write().await.values_mut() {
            *sent = sent.checked_sub(step).unwrap();
        }
        for entry in self.swim.states.write().await.values_mut() {
            entry.last_update = entry.last_update.checked_sub(step).unwrap();
        }
        time::advance(step).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        self.now_ms += STEP_MS;

        let sent = std::mem::take(&mut *self.transport.sent.write().await);
        for (peer, message) in sent {
            match message {
                MembershipProtocolMessage::Swim(SwimMessage::Ping) if peer == TARGET => {
                    self.pings.push(self.now_ms);
                    if self.direct_path_up && self.target_up {
                        self.swim.handle_ack(TARGET).await.unwrap();
                    }
                }
                MembershipProtocolMessage::Swim(SwimMessage::Ping) => {
                    self.swim.handle_ack(peer).await.unwrap();
                }
                MembershipProtocolMessage::Swim(SwimMessage::PingReq { target, .. })
                    if target == TARGET =>
                {
                    self.ping_reqs.push(self.now_ms);
                    if self.target_up {
                        self.swim.handle_ack_response(TARGET).await.unwrap();
                    }
                }
                _ => {}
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
