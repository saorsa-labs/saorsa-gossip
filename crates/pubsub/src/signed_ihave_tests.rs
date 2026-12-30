//! Behaviour and deterministic measurement tests for XX-316 P0 #4 / x0x#2468
//! (reducing signed IHAVE control frames without dropping legacy wire support
//! or weakening authentication).

use super::key_cache::{
    Control, KeyCache, CAP_PRIORITY_HINT_V1, CAP_UNSIGNED_CONTROL_V1, LOCAL_WAVE2_CAPS,
};
use super::tests::{test_peer_id, test_signing_key, RecordingTransport};
use super::wave1_136_tests::negotiate_wave2_pair;
use super::*;
use saorsa_gossip_transport::AuthenticatedSession;

fn session(peer: PeerId, generation: u64) -> AuthenticatedSession {
    AuthenticatedSession { peer, generation }
}

fn setup_wave2_session(
    local: &PlumtreePubSub<RecordingTransport>,
    local_tr: &RecordingTransport,
    peer: PeerId,
    generation: u64,
    now: Instant,
) {
    let sess = session(peer, generation);
    local_tr.set_session(peer, generation);
    let mut kc = local.key_cache.lock().expect("key_cache");
    kc.observe_session(sess, now);
    let hello = kc.next_control(sess, now).expect("hello");
    kc.control_result(sess, &hello, true);
    kc.received_hello(sess);
    let caps = kc.next_control(sess, now).expect("caps");
    kc.control_result(sess, &caps, true);
    kc.received_capabilities(sess, LOCAL_WAVE2_CAPS, Some(LOCAL_WAVE2_CAPS))
        .expect("accept caps");
    let ack = kc.next_control(sess, now).expect("caps ack");
    kc.control_result(sess, &ack, true);
}

fn setup_legacy_sg76_session(
    local: &PlumtreePubSub<RecordingTransport>,
    local_tr: &RecordingTransport,
    peer: PeerId,
    generation: u64,
    now: Instant,
) {
    let sess = session(peer, generation);
    local_tr.set_session(peer, generation);
    let mut kc = local.key_cache.lock().expect("key_cache");
    kc.observe_session(sess, now);
    let hello = kc.next_control(sess, now).expect("hello");
    kc.control_result(sess, &hello, true);
    kc.received_hello(sess);
    // Legacy <=0.5.97 peer acknowledges our pubkey for v3 key-cache Ref
    // encoding (~3,486 B) but never negotiates `Control::Capabilities`.
    kc.acknowledge(sess, &[local.signing_key.peer_id()]);
}

async fn flush(pubsub: &PlumtreePubSub<RecordingTransport>, rotation: &mut LateOfferRotation) {
    PlumtreePubSub::flush_ihave_batches(
        &pubsub.topics,
        &pubsub.transport,
        &pubsub.signing_key,
        &pubsub.stage_stats,
        &pubsub.outbound_budgets,
        IhaveFlushEnv {
            send_path: &pubsub.send_path_context(),
            egress_limiter: &pubsub.egress_limiter,
            late_rotation: rotation,
        },
    )
    .await;
}

/// Queue `id` on `topic` as already advertised to `wave2_peers`, which the
/// separate Wave-2 flush serves, so only the legacy peers gate consumption.
async fn queue_ihave(
    pubsub: &PlumtreePubSub<RecordingTransport>,
    topic: TopicId,
    id: MessageIdType,
    wave2_peers: &[PeerId],
) {
    let mut topics = pubsub.topics.write_topic(&topic).await;
    let state = topics.get_mut(&topic).expect("topic");
    state.push_pending_ihave(id);
    for &peer in wave2_peers {
        state.record_ihave_handoff(&[id], peer);
    }
}

async fn pending_ids(
    pubsub: &PlumtreePubSub<RecordingTransport>,
    topic: TopicId,
) -> Vec<MessageIdType> {
    let topics = pubsub.topics.read_topic(&topic).await;
    let state = topics.get(&topic).expect("topic");
    state.pending_ihave.iter().copied().collect()
}

/// Whether an IHAVE frame is unsigned, and the ids it advertises.
fn ihave_ids(wire: &Bytes) -> (bool, Vec<MessageIdType>) {
    if control_batch::is_control_batch(wire) {
        let batch = control_batch::decode_control_batch(wire).expect("control batch");
        let [control_batch::HopControlOp::IHave { msg_ids, .. }] = batch.ops.as_slice() else {
            panic!("expected one IHAVE op, got {:?}", batch.ops);
        };
        return (true, msg_ids.clone());
    }
    let message = match super::key_cache::decode(wire).expect("signed v3 frame") {
        super::key_cache::Decoded::Full(message, _)
        | super::key_cache::Decoded::Ref(message, _) => message,
    };
    assert_eq!(message.header.kind, MessageKind::IHave);
    let payload = message.payload.expect("IHAVE payload");
    (false, postcard::from_bytes(&payload).expect("IHAVE ids"))
}

/// Flusher tick used to drive [`HandshakePair`].
const CONTROL_TICK: Duration = Duration::from_millis(250);

/// Two nodes running the production control path in both directions: the
/// flusher pass, signed frames on the transport, then the authenticated
/// receive entry point. Only the clock and the link delay are simulated.
struct HandshakePair {
    pubsubs: [PlumtreePubSub<RecordingTransport>; 2],
    transports: [Arc<RecordingTransport>; 2],
    /// One-way delay of frames sent by each node.
    delays: [Duration; 2],
    /// Frames sent by each node: (sent at, already delivered).
    links: [Vec<(Duration, bool)>; 2],
    start: Instant,
    elapsed: Duration,
}

impl HandshakePair {
    fn new(delays: [Duration; 2]) -> Self {
        let keys = [test_signing_key(), test_signing_key()];
        let transports = [0, 1].map(|i| RecordingTransport::new(keys[i].peer_id()));
        let mut nodes = keys.into_iter().zip(&transports).map(|(key, transport)| {
            PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(transport), key, false)
        });
        let pubsubs = [nodes.next().expect("node 0"), nodes.next().expect("node 1")];
        drop(nodes);
        Self {
            pubsubs,
            transports,
            delays,
            links: [Vec::new(), Vec::new()],
            start: Instant::now(),
            elapsed: Duration::ZERO,
        }
    }

    /// `node`'s view of its session with the other node.
    fn session(&self, node: usize) -> AuthenticatedSession {
        session(self.pubsubs[1 - node].peer_id, 1)
    }

    /// Register the session on `node`'s transport and observe it by sending
    /// ordinary traffic, as production does.
    fn connect(&self, node: usize) {
        let peer = self.session(node).peer;
        self.transports[node].set_session(peer, 1);
        self.pubsubs[node].transport.wire_bytes_for_peer(
            peer,
            &Bytes::from_static(b"frame"),
            TopicPriority::Normal,
        );
    }

    async fn flush_control(&mut self, node: usize) {
        let pubsub = &self.pubsubs[node];
        let now = self.start + self.elapsed;
        assert!(
            PlumtreePubSub::<RecordingTransport>::flush_key_cache_controls(
                &pubsub.key_cache,
                &pubsub.transport,
                &pubsub.signing_key,
                &pubsub.egress_limiter,
                &pubsub.stage_stats,
                || now,
            )
            .await
        );
        let sent = self.transports[node].sent_frames().len();
        self.links[node].resize(sent, (self.elapsed, false));
    }

    /// Deliver `node`'s frames that are due; returns each receive result.
    async fn deliver_from(&mut self, node: usize) -> Vec<Result<()>> {
        let frames = self.transports[node].sent_frames();
        let receiver_session = self.session(1 - node);
        let mut results = Vec::new();
        for (index, (_, _, wire)) in frames.into_iter().enumerate() {
            let (sent_at, delivered) = self.links[node][index];
            if delivered || sent_at + self.delays[node] > self.elapsed {
                continue;
            }
            self.links[node][index].1 = true;
            results.push(
                self.pubsubs[1 - node]
                    .handle_authenticated_message(receiver_session, wire)
                    .await,
            );
        }
        results
    }

    /// Run both flushers and links until `until` after the start.
    async fn run_until(&mut self, until: Duration) {
        loop {
            // A received control wakes the flusher, so settle within the tick.
            loop {
                let mut delivered = 0;
                for node in [0, 1] {
                    self.flush_control(node).await;
                    for result in self.deliver_from(node).await {
                        result.expect("control frame accepted");
                        delivered += 1;
                    }
                }
                if delivered == 0 {
                    break;
                }
            }
            if self.elapsed >= until {
                return;
            }
            self.elapsed += CONTROL_TICK;
        }
    }

    /// (`Hello`, `Capabilities`) frames `node` has put on the wire.
    fn sent_controls(&self, node: usize) -> (usize, usize) {
        let mut counts = (0, 0);
        for message in self.transports[node]
            .sent_messages_of_kind_to(self.session(node).peer, MessageKind::Ping)
        {
            let payload = message.payload.expect("control payload");
            match super::key_cache::decode_control(&payload).expect("control") {
                Control::Hello { .. } => counts.0 += 1,
                Control::Capabilities { .. } => counts.1 += 1,
                Control::Ack { .. } => {}
                other => panic!("unexpected control {other:?}"),
            }
        }
        counts
    }

    /// Drop `node`'s key-cache state while the connection stays up, as a
    /// flusher pass does when the transport briefly reports no session.
    fn lose_session_state(&self, node: usize) {
        let mut cache = self.pubsubs[node].key_cache.lock().expect("key_cache");
        cache.forget_stale(self.session(node));
    }

    /// Cache `id` on node 0 as a local publish whose announce to node 1 is
    /// still owed.
    async fn owe_retained_announce(&self, topic: TopicId, id: MessageIdType) {
        let peer = self.session(0).peer;
        let mut topics = self.pubsubs[0].topics.write_topic(&topic).await;
        let state = topics
            .entry(topic)
            .or_insert_with(|| self.pubsubs[0].new_topic_state());
        state.eager_peers.insert(peer);
        let mut header = MessageHeader::new(topic, MessageKind::Eager, 10);
        header.msg_id = id;
        state.cache_message(id, Bytes::from_static(b"local"), header, true);
        state.queue_retained_announce(id, &[peer], self.start);
    }

    /// Flush node 0's IHAVEs; returns each frame's (is unsigned, ids).
    async fn flush_adverts(
        &mut self,
        rotation: &mut LateOfferRotation,
    ) -> Vec<(bool, Vec<MessageIdType>)> {
        let before = self.transports[0].sent_frames().len();
        flush(&self.pubsubs[0], rotation).await;
        let frames = self.transports[0].sent_frames();
        self.links[0].resize(frames.len(), (self.elapsed, false));
        frames[before..]
            .iter()
            .map(|(_, _, wire)| ihave_ids(wire))
            .collect()
    }

    fn supports_v3(&self, node: usize) -> bool {
        let cache = self.pubsubs[node].key_cache.lock().expect("key_cache");
        cache.supports_v3(self.session(node))
    }

    fn supports_wave2(&self, node: usize) -> bool {
        let cache = self.pubsubs[node].key_cache.lock().expect("key_cache");
        cache.supports_cap(self.session(node), CAP_UNSIGNED_CONTROL_V1)
    }
}

/// The mixed-fleet CI race: a peer with Wave 2 disabled repeats `Hello`
/// because ours is late. It never sends `Capabilities`, so it must still see
/// exactly one probe.
#[tokio::test]
async fn late_hello_to_caps_disabled_peer_sends_one_capabilities_probe() {
    // (delay of our frames, Hellos the peer sends before ours arrives)
    for (delay_ms, peer_hellos) in [(0, 1), (1_500, 2), (20_000, 5)] {
        let mut pair = HandshakePair::new([Duration::from_millis(delay_ms), Duration::ZERO]);
        pair.pubsubs[1].set_wave2_capabilities_enabled(false);
        pair.connect(0);
        pair.connect(1);
        pair.run_until(Duration::from_secs(60)).await;

        assert_eq!(
            pair.sent_controls(1),
            (peer_hellos, 0),
            "delay {delay_ms} ms: the peer must repeat Hello until ours arrives"
        );
        assert_eq!(
            pair.sent_controls(0),
            (5, 1),
            "delay {delay_ms} ms: bounded Hello retries and one Capabilities probe"
        );
        for node in [0, 1] {
            assert!(pair.supports_v3(node), "delay {delay_ms} ms, node {node}");
            assert!(!pair.supports_wave2(node));
        }
    }
}

#[tokio::test]
async fn wave2_pair_converges_through_production_path_after_late_hello() {
    let mut pair = HandshakePair::new([Duration::from_millis(1_500), Duration::ZERO]);
    pair.connect(0);
    pair.connect(1);
    pair.run_until(Duration::from_secs(5)).await;
    assert!(pair.supports_wave2(0) && pair.supports_wave2(1));

    let settled = [pair.sent_controls(0), pair.sent_controls(1)];
    pair.run_until(Duration::from_secs(60)).await;
    assert_eq!(
        [pair.sent_controls(0), pair.sent_controls(1)],
        settled,
        "no handshake frames after confirmation"
    );
}

#[tokio::test]
async fn wave2_pair_recovers_after_receiver_drops_hello_as_stale_session() {
    let mut pair = HandshakePair::new([Duration::ZERO; 2]);
    // Node 1 has not registered the connection yet, so it drops our Hello.
    pair.connect(0);
    pair.flush_control(0).await;
    let dropped = pair.deliver_from(0).await;
    assert!(matches!(dropped.as_slice(), [Err(_)]), "{dropped:?}");
    pair.run_until(Duration::from_millis(500)).await;
    assert!(!pair.supports_v3(0));

    pair.connect(1);
    pair.run_until(Duration::from_secs(2)).await;
    assert!(pair.supports_wave2(0) && pair.supports_wave2(1));
}

/// One side loses its key-cache state while the connection stays up. The
/// confirmed side must answer the new `Hello`, use signed adverts until the
/// peer confirms again, and replay the advert the peer rejected meanwhile.
#[tokio::test]
async fn one_sided_session_loss_reconfirms_and_replays_rejected_adverts() {
    let topic = TopicId::new([0x5e; 32]);
    let mut pair = HandshakePair::new([Duration::ZERO; 2]);
    pair.connect(0);
    pair.connect(1);
    pair.run_until(Duration::from_secs(1)).await;
    assert!(pair.supports_wave2(0) && pair.supports_wave2(1));

    // More episodes than the per-episode retry cap: recovery must not run out.
    for episode in 0..6u8 {
        let (lost, during) = ([0x10 + episode; 32], [0x20 + episode; 32]);
        // The control token bucket allows a burst of 8; let it refill.
        pair.run_until(pair.elapsed + Duration::from_secs(1)).await;
        let caps_before = pair.sent_controls(0).1;
        let mut rotation = LateOfferRotation::default();
        pair.lose_session_state(1);

        // Node 0 cannot know yet, so this advert goes unsigned and is
        // rejected although node 0 records it as delivered.
        pair.owe_retained_announce(topic, lost).await;
        assert_eq!(
            pair.flush_adverts(&mut rotation).await,
            [(true, vec![lost])]
        );
        let rejected = pair.deliver_from(0).await;
        assert!(matches!(rejected.as_slice(), [Err(_)]), "{rejected:?}");

        // Node 1's new Hello reaches node 0: adverts are signed again, and
        // node 1 accepts them before the handshake completes.
        pair.flush_control(1).await;
        for result in pair.deliver_from(1).await {
            result.expect("Hello accepted");
        }
        assert!(!pair.supports_wave2(0), "episode {episode}: not suspended");
        pair.owe_retained_announce(topic, during).await;
        assert_eq!(
            pair.flush_adverts(&mut rotation).await,
            [(false, vec![during])],
            "episode {episode}: a resyncing peer needs the signed form"
        );
        let accepted = pair.deliver_from(0).await;
        assert!(matches!(accepted.as_slice(), [Ok(())]), "{accepted:?}");

        // No clock advance: the echo alone rebuilds both sides.
        pair.run_until(pair.elapsed).await;
        assert!(
            pair.supports_wave2(0) && pair.supports_wave2(1),
            "episode {episode}: session did not reconfirm"
        );
        assert_eq!(pair.sent_controls(0).1 - caps_before, 1, "one echo");

        let replayed = pair.flush_adverts(&mut rotation).await;
        assert!(
            matches!(replayed.as_slice(), [(true, ids)] if ids.contains(&lost)),
            "episode {episode}: rejected advert not replayed: {replayed:?}"
        );
        let accepted = pair.deliver_from(0).await;
        assert!(matches!(accepted.as_slice(), [Ok(())]), "{accepted:?}");
    }
}

#[tokio::test]
async fn one_sided_session_loss_recovers_when_the_echo_is_lost() {
    let mut pair = HandshakePair::new([Duration::ZERO; 2]);
    pair.connect(0);
    pair.connect(1);
    pair.run_until(Duration::from_secs(1)).await;

    pair.lose_session_state(1);
    pair.connect(1);
    pair.flush_control(1).await;
    for result in pair.deliver_from(1).await {
        result.expect("Hello accepted");
    }
    pair.flush_control(0).await;
    let echo = pair.links[0].last_mut().expect("echo sent");
    assert!(!echo.1, "the echo must still be in flight");
    echo.1 = true;

    pair.run_until(Duration::from_secs(5)).await;
    assert!(pair.supports_wave2(0) && pair.supports_wave2(1));
}

/// A peer that lost its state also forgot that we know its key. It must be
/// acknowledged again, or its signed frames stay in 5.4 KiB full-key form.
#[test]
fn repeated_hello_after_state_loss_reacknowledges_the_peer_key() {
    let key = test_signing_key();
    let now = HandshakePair::new([Duration::ZERO; 2]).start;
    let peer = session(key.peer_id(), 1);
    let mut cache = KeyCache::default();
    cache.observe_session(peer, now);
    cache.received_hello(peer);
    cache
        .received_capabilities(peer, LOCAL_WAVE2_CAPS, Some(LOCAL_WAVE2_CAPS))
        .expect("confirmed");
    let acks_after_frame = |cache: &mut KeyCache| {
        cache.note_verified_key(key.peer_id(), key.public_key().to_vec(), Some(peer));
        let mut acks = 0;
        while let Some(control) = cache.next_control(peer, now) {
            cache.control_result(peer, &control, true);
            acks += usize::from(matches!(control, Control::Ack { .. }));
        }
        acks
    };
    assert_eq!(acks_after_frame(&mut cache), 1);
    assert_eq!(acks_after_frame(&mut cache), 0, "acknowledged once");
    cache.received_hello(peer);
    assert_eq!(acks_after_frame(&mut cache), 1, "acknowledged again");
}

/// A withheld or stranded advert must be retired when its legacy target turns
/// out to hold every id already, or it is re-sent signed after the batch.
#[tokio::test]
async fn excluded_legacy_peer_retires_withheld_and_stranded_entries() {
    let key = test_signing_key();
    let transport = RecordingTransport::new(key.peer_id());
    let (holder, other) = (test_peer_id(201), test_peer_id(202));
    transport.set_connected_peer_ids(vec![holder, other]);
    let pubsub =
        PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&transport), key, false);
    let start = HandshakePair::new([Duration::ZERO; 2]).start;
    for peer in [holder, other] {
        setup_legacy_sg76_session(&pubsub, &transport, peer, 1, start);
    }
    let topic = TopicId::new([0x7a; 32]);
    let id = [0x7b; 32];
    {
        let mut topics = pubsub.topics.write_topic(&topic).await;
        let state = topics
            .entry(topic)
            .or_insert_with(|| pubsub.new_topic_state());
        state.queue_retained_announce(id, &[holder, other], start);
        state.queue_stranded_ihave(id, &[holder, other]);
        state.exclude_peer_from_ihave(id, holder, start);
        state.push_pending_ihave(id);
    }
    let mut rotation = LateOfferRotation::default();
    for _ in 0..3 {
        flush(&pubsub, &mut rotation).await;
    }

    let recipients: Vec<PeerId> = transport.sent_frames().iter().map(|f| f.0).collect();
    assert_eq!(recipients, [other], "only the peer without the id is told");
    let topics = pubsub.topics.read_topic(&topic).await;
    let state = topics.get(&topic).expect("topic");
    assert!(state.pending_ihave.is_empty());
    assert!(state.lazy_withheld.is_empty(), "withheld entry leaked");
    let stranded = &state.stranded_ihave[0];
    assert!(
        stranded.advertised.contains(&holder) && stranded.advertised.contains(&other),
        "both stranded targets must be retired"
    );
}

/// The unsigned path records its whole batch as advertised, so no producer may
/// hand it more ids than one control op carries. Overfill each producer.
#[tokio::test]
async fn unsigned_batches_never_exceed_one_control_op() {
    let cap = control_batch::MAX_IDS_PER_CONTROL_OP;
    let mut pair = HandshakePair::new([Duration::ZERO; 2]);
    pair.connect(0);
    pair.connect(1);
    pair.run_until(Duration::from_secs(1)).await;
    let peer = pair.session(0).peer;
    let id = |index: usize| {
        let mut id = [0x3c; 32];
        id[..8].copy_from_slice(&(index as u64).to_le_bytes());
        id
    };

    // Retained announces: the entry list evicts its oldest id at the cap.
    let retained_topic = TopicId::new([0x31; 32]);
    // Late local offers: the 1,025th id moves to a second page.
    let late_topic = TopicId::new([0x32; 32]);
    for (topic, retained) in [(retained_topic, true), (late_topic, false)] {
        let mut topics = pair.pubsubs[0].topics.write_topic(&topic).await;
        let state = topics
            .entry(topic)
            .or_insert_with(|| pair.pubsubs[0].new_topic_state());
        state.eager_peers.insert(peer);
        for index in 0..=cap {
            if retained {
                state.queue_retained_announce(id(index), &[peer], pair.start);
            } else {
                let mut header = MessageHeader::new(topic, MessageKind::Eager, 10);
                header.msg_id = id(index);
                state.cache_message(id(index), Bytes::from_static(b"late"), header, true);
            }
        }
        if !retained {
            state.queue_late_local_offer(peer, pair.start + Duration::from_secs(60));
        }
        // Deferred IWANTs: one id over the shared cap is refused.
        let ids: Vec<MessageIdType> = (0..=cap).map(id).collect();
        assert!(!state.retain_deferred_iwant(peer, &ids, pair.start));
    }

    let mut rotation = LateOfferRotation::default();
    let mut frames = pair.flush_adverts(&mut rotation).await;
    frames.extend(pair.flush_adverts(&mut rotation).await);
    let mut sizes: Vec<usize> = frames.iter().map(|(_, ids)| ids.len()).collect();
    sizes.sort_unstable();
    assert_eq!(sizes, [1, cap, cap]);
    assert!(frames.iter().all(|(unsigned, _)| *unsigned));
    for result in pair.deliver_from(0).await {
        result.expect("receiver accepts a full batch");
    }
    let late: HashSet<MessageIdType> = (0..=cap).map(id).collect();
    let advertised: HashSet<MessageIdType> = frames.into_iter().flat_map(|(_, ids)| ids).collect();
    assert_eq!(advertised, late, "no id may be dropped by truncation");
}

#[test]
fn key_cache_handshake_recovers_from_dropped_hello_and_dropped_caps_ack() {
    let now = Instant::now();
    let peer_a = test_peer_id(1);
    let peer_b = test_peer_id(2);
    let sa = session(peer_b, 1);
    let sb = session(peer_a, 1);

    // Case 1: B's Hello is dropped in flight; B receives A's Hello and sends
    // Capabilities. A receives Capabilities before Hello and must unblock
    // immediately rather than deadlocking in 5.4 KiB Full-key mode forever.
    let mut a = KeyCache::default();
    let mut b = KeyCache::default();
    assert!(a.observe_session(sa, now));
    assert!(!a.observe_session(sa, now));
    assert!(b.observe_session(sb, now));

    let a_hello = a.next_control(sa, now).expect("a hello");
    a.control_result(sa, &a_hello, true);
    let b_hello = b.next_control(sb, now).expect("b hello");
    b.control_result(sb, &b_hello, true);
    // Deliver A -> B Hello, DROP B -> A Hello.
    b.received_hello(sb);

    // B sends initial Capabilities; deliver to A even though A missed B's Hello.
    let b_caps = b.next_control(sb, now).expect("b caps");
    b.control_result(sb, &b_caps, true);
    let Control::Capabilities {
        flags: bf,
        acked_peer_flags: ba,
    } = b_caps
    else {
        panic!("expected b caps");
    };
    a.received_capabilities(sa, bf, ba)
        .expect("a accepts capabilities before hello");
    assert!(a.supports_v3(sa), "capabilities receipt implies v3 hello");

    // A must now emit its confirmation echo, and both sides converge to Wave 2.
    let a_ack = a.next_control(sa, now).expect("a caps ack");
    a.control_result(sa, &a_ack, true);
    let Control::Capabilities {
        flags: af,
        acked_peer_flags: aa,
    } = a_ack
    else {
        panic!("expected a caps ack");
    };
    assert_eq!(aa, Some(LOCAL_WAVE2_CAPS));
    b.received_capabilities(sb, af, aa)
        .expect("b accepts a caps ack");
    let b_ack = b.next_control(sb, now).expect("b caps ack");
    b.control_result(sb, &b_ack, true);
    let Control::Capabilities {
        flags: bf2,
        acked_peer_flags: ba2,
    } = b_ack
    else {
        panic!("expected b caps ack");
    };
    a.received_capabilities(sa, bf2, ba2)
        .expect("a accepts b caps ack");
    assert!(a.supports_cap(sa, CAP_UNSIGNED_CONTROL_V1));
    assert!(b.supports_cap(sb, CAP_UNSIGNED_CONTROL_V1));
    assert!(a.next_control(sa, now + Duration::from_secs(30)).is_none());
    assert!(b.next_control(sb, now + Duration::from_secs(30)).is_none());

    // Case 2: Both Hellos succeed, A sends Caps -> B receives and replies with
    // confirmation echo, and B's confirmation echo is DROPPED in flight.
    // Bounded backoff retry on A must cause B to re-ack so both sides confirm
    // with zero ping-pong afterward.
    let mut a2 = KeyCache::default();
    let mut b2 = KeyCache::default();
    a2.observe_session(sa, now);
    b2.observe_session(sb, now);
    let ah = a2.next_control(sa, now).expect("a2 hello");
    a2.control_result(sa, &ah, true);
    let bh = b2.next_control(sb, now).expect("b2 hello");
    b2.control_result(sb, &bh, true);
    a2.received_hello(sa);
    b2.received_hello(sb);

    let a_caps = a2.next_control(sa, now).expect("a2 caps");
    a2.control_result(sa, &a_caps, true);
    let Control::Capabilities {
        flags: af,
        acked_peer_flags: aa,
    } = a_caps
    else {
        panic!("expected a2 caps");
    };
    b2.received_capabilities(sb, af, aa).expect("b2 recv caps");
    // B sends confirmation echo -> DROPPED in flight!
    let dropped_b_ack = b2.next_control(sb, now).expect("b2 ack");
    b2.control_result(sb, &dropped_b_ack, true);
    assert!(!a2.supports_cap(sa, CAP_UNSIGNED_CONTROL_V1));
    assert!(!b2.supports_cap(sb, CAP_UNSIGNED_CONTROL_V1));

    // After backoff, A (which still has `caps_received == false`) retries only
    // `Hello` so legacy peers never see a second `Capabilities` probe, while B
    // (which has `caps_received == true`) retries its confirmation echo
    // `Capabilities { acked_peer_flags: Some(A) }`. Receiving B's echo lets A
    // confirm Wave 2 and reply with its own echo so both sides converge.
    let mut t = now;
    for step_secs in [1u64, 2, 4, 8] {
        t += Duration::from_secs(step_secs);
        while let Some(ctrl) = a2.next_control(sa, t) {
            a2.control_result(sa, &ctrl, true);
            match ctrl {
                Control::Hello { .. } => b2.received_hello(sb),
                Control::Capabilities {
                    flags,
                    acked_peer_flags,
                } => {
                    b2.received_capabilities(sb, flags, acked_peer_flags)
                        .expect("b2 recv retry");
                }
                _ => {}
            }
        }
        while let Some(ctrl) = b2.next_control(sb, t) {
            b2.control_result(sb, &ctrl, true);
            match ctrl {
                Control::Hello { .. } => a2.received_hello(sa),
                Control::Capabilities {
                    flags,
                    acked_peer_flags,
                } => {
                    a2.received_capabilities(sa, flags, acked_peer_flags)
                        .expect("a2 recv retry");
                }
                _ => {}
            }
        }
        if a2.supports_cap(sa, CAP_UNSIGNED_CONTROL_V1)
            && b2.supports_cap(sb, CAP_UNSIGNED_CONTROL_V1)
        {
            break;
        }
    }
    assert!(
        a2.supports_cap(sa, CAP_UNSIGNED_CONTROL_V1),
        "A must recover Wave 2 after dropped B confirmation echo"
    );
    assert!(
        b2.supports_cap(sb, CAP_UNSIGNED_CONTROL_V1),
        "B must confirm Wave 2 after recovery"
    );
    assert!(
        a2.next_control(sa, t + Duration::from_secs(60)).is_none(),
        "no further handshake frames after confirmation"
    );
    assert!(
        b2.next_control(sb, t + Duration::from_secs(60)).is_none(),
        "no further handshake frames after confirmation"
    );

    // Case 3: both Hellos arrive but BOTH initial Capabilities are lost. Neither
    // side can tell the other from a peer with Wave 2 disabled, so they must
    // stay on signed v3 frames rather than send a second Capabilities probe.
    let (mut sa, mut sb) = (sa, sb);
    let mut a3 = KeyCache::default();
    let mut b3 = KeyCache::default();
    a3.observe_session(sa, now);
    b3.observe_session(sb, now);
    for (cache, s) in [(&mut a3, sa), (&mut b3, sb)] {
        let hello = cache.next_control(s, now).expect("hello");
        cache.control_result(s, &hello, true);
        cache.received_hello(s);
        let lost_caps = cache.next_control(s, now).expect("caps");
        assert!(matches!(lost_caps, Control::Capabilities { .. }));
        cache.control_result(s, &lost_caps, true);
    }
    let mut hellos = 0usize;
    for secs in 1..=60u64 {
        let t = now + Duration::from_secs(secs);
        for _ in 0..2 {
            while let Some(ctrl) = a3.next_control(sa, t) {
                assert!(matches!(ctrl, Control::Hello { .. }), "{ctrl:?}");
                a3.control_result(sa, &ctrl, true);
                b3.received_hello(sb);
                hellos += 1;
            }
            std::mem::swap(&mut a3, &mut b3);
            std::mem::swap(&mut sa, &mut sb);
        }
    }
    assert_eq!(hellos, 8, "four bounded Hello retries per side");
    for (cache, s) in [(&a3, sa), (&b3, sb)] {
        assert!(cache.supports_v3(s));
        assert!(!cache.supports_cap(s, CAP_UNSIGNED_CONTROL_V1));
    }
}

#[test]
fn key_cache_handshake_retries_are_bounded_and_legacy_safe() {
    let now = Instant::now();
    let peer = session(test_peer_id(2), 1);

    // `hello_back`: a <=0.5.97 SG76 peer answers Hello and ignores Capabilities;
    // a pre-SG76 peer answers nothing at all.
    for hello_back in [true, false] {
        let mut modern = KeyCache::default();
        modern.observe_session(peer, now);
        let (mut hello_at, mut caps) = (Vec::new(), 0usize);
        for secs in 0..=120u64 {
            while let Some(ctrl) = modern.next_control(peer, now + Duration::from_secs(secs)) {
                modern.control_result(peer, &ctrl, true);
                match ctrl {
                    Control::Hello { .. } => hello_at.push(secs),
                    Control::Capabilities { .. } => caps += 1,
                    other => panic!("unexpected control {other:?}"),
                }
                if hello_back && secs == 0 && caps == 0 {
                    modern.received_hello(peer);
                }
            }
        }
        // Initial Hello, then exactly 4 retries backing off 1, 2, 4, 8 s.
        assert_eq!(hello_at, [0, 1, 3, 7, 15], "hello_back={hello_back}");
        assert_eq!(
            caps,
            usize::from(hello_back),
            "a legacy peer must see at most one Capabilities probe per session"
        );
        assert_eq!(modern.supports_v3(peer), hello_back);
        assert!(!modern.supports_cap(peer, CAP_UNSIGNED_CONTROL_V1));
    }

    // A peer that keeps repeating unconfirmed Capabilities gets the first
    // confirmation echo plus at most 4 repeats.
    let mut modern = KeyCache::default();
    modern.observe_session(peer, now);
    let hello = modern.next_control(peer, now).expect("hello");
    modern.control_result(peer, &hello, true);
    modern
        .received_capabilities(peer, LOCAL_WAVE2_CAPS, Some(LOCAL_WAVE2_CAPS))
        .expect("confirmed");
    let mut echoes = 0usize;
    for secs in 1..=20u64 {
        // Duplicates arriving before the echo drains share one budget unit.
        for _ in 0..3 {
            modern
                .received_capabilities(peer, LOCAL_WAVE2_CAPS, None)
                .expect("repeat");
        }
        while let Some(ctrl) = modern.next_control(peer, now + Duration::from_secs(secs)) {
            modern.control_result(peer, &ctrl, true);
            echoes += 1;
        }
    }
    assert_eq!(echoes, 5, "re-acknowledgement must be bounded");
}

#[tokio::test(start_paused = true)]
async fn new_session_wakes_handshake_flusher_without_waiting_for_its_tick() {
    let key = test_signing_key();
    let transport = RecordingTransport::new(key.peer_id());
    let pubsub =
        PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&transport), key, false);
    pubsub.spawn_key_cache_control_flusher();
    // Consume the flusher's immediate first tick; the next is 240 ms away.
    tokio::time::sleep(Duration::from_millis(10)).await;

    let peer = test_peer_id(2);
    transport.set_session(peer, 1);
    pubsub.transport.wire_bytes_for_peer(
        peer,
        &Bytes::from_static(b"frame"),
        TopicPriority::Normal,
    );
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(
        transport.send_count_to(peer),
        1,
        "Hello must follow a new session immediately, not on the 250 ms tick"
    );
    let _ = pubsub.shutdown().await;
}

/// Real flusher cadence: one new message every 100 ms for 3 s, to one legacy
/// lazy peer, on a Normal and a Critical topic.
#[tokio::test(start_paused = true)]
async fn legacy_flusher_coalesces_normal_to_300ms_and_keeps_critical_at_100ms() {
    const MESSAGES: u8 = 30;
    let key = test_signing_key();
    let transport = RecordingTransport::new(key.peer_id());
    let pubsub =
        PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&transport), key, false);
    let peer = test_peer_id(2);
    transport.set_connected_peer_ids(vec![peer]);
    let normal = TopicId::new([0xD1; 32]);
    let critical = TopicId::new([0xD2; 32]);
    pubsub
        .admission()
        .registry()
        .register(critical, TopicPriority::Critical);
    for topic in [normal, critical] {
        let mut topics = pubsub.topics.write_topic(&topic).await;
        let state = topics
            .entry(topic)
            .or_insert_with(|| pubsub.new_topic_state());
        state.lazy_peers.insert(peer);
    }
    pubsub.spawn_ihave_flusher();
    // Off the tick boundaries (start jitter is < 20 ms).
    tokio::time::sleep(Duration::from_millis(50)).await;
    for i in 0..MESSAGES {
        queue_ihave(&pubsub, normal, [i; 32], &[]).await;
        queue_ihave(&pubsub, critical, [i; 32], &[]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let sent = transport.sent_messages_of_kind_to(peer, MessageKind::IHave);
    let batches = |topic: TopicId| -> Vec<Vec<MessageIdType>> {
        sent.iter()
            .filter(|m| m.header.topic == topic)
            .map(|m| postcard::from_bytes(m.payload.as_ref().expect("payload")).expect("ids"))
            .collect()
    };
    let expected: Vec<MessageIdType> = (0..MESSAGES).map(|i| [i; 32]).collect();
    let (normal_batches, critical_batches) = (batches(normal), batches(critical));
    eprintln!(
        "legacy cadence, {MESSAGES} messages in 3 s: normal={} frames, critical={} frames",
        normal_batches.len(),
        critical_batches.len()
    );
    assert_eq!(normal_batches.concat(), expected, "each id exactly once");
    assert_eq!(critical_batches.concat(), expected, "each id exactly once");
    assert_eq!(critical_batches.len(), usize::from(MESSAGES));
    assert!(
        (10..=11).contains(&normal_batches.len()),
        "Normal must flush on every third 100 ms tick, got {}",
        normal_batches.len()
    );
    assert!(normal_batches.iter().all(|ids| ids.len() <= 3));
    assert!(pending_ids(&pubsub, normal).await.is_empty());
    let _ = pubsub.shutdown().await;
}

/// A sampled legacy peer refused by the byte budget must still get its advert
/// when the next rotating sample does not pick it.
#[tokio::test]
async fn budget_deferred_legacy_advert_survives_resampling() {
    let now = Instant::now();
    let key = test_signing_key();
    let transport = RecordingTransport::new(key.peer_id());
    let pubsub =
        PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&transport), key, false);
    let wave2_peers: Vec<PeerId> = (1..=38).map(|i| test_peer_id(100 + i)).collect();
    let legacy_peers: Vec<PeerId> = (1..=3).map(|i| test_peer_id(200 + i)).collect();
    let all_peers = [wave2_peers.clone(), legacy_peers.clone()].concat();
    transport.set_connected_peer_ids(all_peers.clone());
    for &p in &wave2_peers {
        setup_wave2_session(&pubsub, &transport, p, 1, now);
    }
    for &p in &legacy_peers {
        setup_legacy_sg76_session(&pubsub, &transport, p, 1, now);
    }

    // A tick that samples two legacy peers, followed by one that samples none.
    let topic = TopicId::new([0xE1; 32]);
    let (tick, sampled) = {
        let mut topics = pubsub.topics.write_topic(&topic).await;
        let state = topics
            .entry(topic)
            .or_insert_with(|| pubsub.new_topic_state());
        state.lazy_peers.extend(all_peers);
        let legacy_sample = |tick| -> Vec<PeerId> {
            state
                .sample_lazy_peers_for_wave2(topic, tick, WAVE2_D_LAZY_CAP)
                .into_iter()
                .filter(|p| legacy_peers.contains(p))
                .collect()
        };
        (0..10_000)
            .map(|tick| (tick, legacy_sample(tick)))
            .find(|(tick, peers)| peers.len() == 2 && legacy_sample(tick + 1).is_empty())
            .expect("sample pattern")
    };

    // Budget for exactly one ~3.5 KB signed frame per refill.
    assert!(pubsub.configure_leaf_egress(Some(LeafEgressConfig {
        soft_bytes_per_second: 0,
        hard_bytes_per_second: 4_500,
        burst_bytes: 4_500,
        max_serialized_frame_bytes: 4_500,
        policy: BytePolicy::ShedNormal,
    })));
    pubsub
        .egress_limiter
        .advance_virtual_clock_for_test(Duration::ZERO);

    let id = [0xE2; 32];
    queue_ihave(&pubsub, topic, id, &wave2_peers).await;
    let mut rotation = LateOfferRotation {
        legacy_lazy_sample_tick: tick,
        ..LateOfferRotation::default()
    };
    flush(&pubsub, &mut rotation).await;
    let served = |peers: &[PeerId]| peers.iter().map(|p| transport.send_count_to(*p)).sum();
    let first: usize = served(&sampled);
    assert_eq!(first, 1, "budget admits one of the two sampled peers");
    assert_eq!(pending_ids(&pubsub, topic).await, [id]);

    pubsub.egress_limiter.refill_one_second_for_test();
    flush(&pubsub, &mut rotation).await;
    for p in &sampled {
        assert_eq!(
            transport.send_count_to(*p),
            1,
            "each sampled peer must get the advert exactly once"
        );
    }
    assert!(pending_ids(&pubsub, topic).await.is_empty());

    // Cleanup edge case 1: an owed peer already satisfied via another path
    // (`!ihave_target_pending`) is dropped from `legacy_ihave_owed` on the
    // next flush even while `pending_ihave` stays non-empty.
    let id2 = [0xE3; 32];
    queue_ihave(&pubsub, topic, id2, &wave2_peers).await;
    {
        let mut topics = pubsub.topics.write_topic(&topic).await;
        let state = topics.get_mut(&topic).expect("topic");
        state.legacy_ihave_owed.insert(legacy_peers[0]);
        state.record_ihave_handoff(&[id2], legacy_peers[0]);
        state.legacy_ihave_owed.insert(legacy_peers[1]);
        state.legacy_ihave_owed.insert(legacy_peers[2]);
    }
    pubsub.egress_limiter.refill_one_second_for_test();
    flush(&pubsub, &mut rotation).await;
    {
        let topics = pubsub.topics.read_topic(&topic).await;
        let state = topics.get(&topic).expect("topic");
        assert!(
            !state.pending_ihave.is_empty(),
            "one owed peer remains budget-deferred so pending_ihave is still non-empty"
        );
        assert!(
            !state.legacy_ihave_owed.contains(&legacy_peers[0]),
            "already-satisfied peer must be pruned from legacy_ihave_owed"
        );
    }

    // Cleanup edge case 2: when `lazy_peers.len() <= WAVE2_D_LAZY_CAP`, a
    // peer removed from `lazy_peers` is still pruned from `legacy_ihave_owed`
    // while `pending_ihave` remains non-empty.
    let removed_legacy = legacy_peers[0];
    let kept_legacy_a = legacy_peers[1];
    let kept_legacy_b = legacy_peers[2];
    {
        let mut topics = pubsub.topics.write_topic(&topic).await;
        let state = topics.get_mut(&topic).expect("topic");
        state.lazy_peers.clear();
        state.lazy_peers.insert(kept_legacy_a);
        state.lazy_peers.insert(kept_legacy_b);
        state.legacy_ihave_owed.insert(removed_legacy);
        state.legacy_ihave_owed.insert(kept_legacy_a);
        state.legacy_ihave_owed.insert(kept_legacy_b);
        // Ensure both kept peers are pending for a fresh id so one stays
        // budget-deferred and `pending_ihave` stays non-empty after the flush.
        let id3 = [0xE4; 32];
        state.pending_ihave.clear();
        state.ihave_advertised.clear();
        state.push_pending_ihave(id3);
    }
    pubsub.egress_limiter.refill_one_second_for_test();
    flush(&pubsub, &mut rotation).await;
    {
        let topics = pubsub.topics.read_topic(&topic).await;
        let state = topics.get(&topic).expect("topic");
        assert!(
            state.lazy_peers.len() <= WAVE2_D_LAZY_CAP,
            "test precondition: lazy_peers <= cap"
        );
        assert!(
            !state.pending_ihave.is_empty(),
            "one kept peer remains budget-deferred so pending_ihave is still non-empty"
        );
        assert!(
            !state.legacy_ihave_owed.contains(&removed_legacy),
            "peer removed from lazy_peers must be pruned from legacy_ihave_owed even when lazy_peers <= cap"
        );
    }
}

#[tokio::test]
async fn flush_ihave_uses_unsigned_control_for_wave2_late_offers_and_retained_announces() {
    let local_key = test_signing_key();
    let local_id = local_key.peer_id();
    let wave2_key = test_signing_key();
    let wave2_id = wave2_key.peer_id();
    let legacy_key = test_signing_key();
    let legacy_id = legacy_key.peer_id();

    let local_tr = RecordingTransport::new(local_id);
    let wave2_tr = RecordingTransport::new(wave2_id);
    local_tr.set_connected_peer_ids(vec![wave2_id, legacy_id]);
    wave2_tr.set_connected_peer_ids(vec![local_id]);

    let local =
        PlumtreePubSub::new_with_task_control(local_id, Arc::clone(&local_tr), local_key, false);
    let wave2 =
        PlumtreePubSub::new_with_task_control(wave2_id, Arc::clone(&wave2_tr), wave2_key, false);

    let now = Instant::now();
    negotiate_wave2_pair(&local, &local_tr, &wave2, &wave2_tr, 1, now).await;
    setup_legacy_sg76_session(&local, &local_tr, legacy_id, 1, now);

    let topic = TopicId::new([0x42; 32]);
    let msg_retained = [0x11; 32];
    let msg_late = [0x22; 32];
    {
        let mut topics = local.topics.write_topic(&topic).await;
        let state = topics
            .entry(topic)
            .or_insert_with(|| local.new_topic_state());
        let mut hdr_retained = MessageHeader::new(topic, MessageKind::Eager, 10);
        hdr_retained.msg_id = msg_retained;
        state.cache_message(
            msg_retained,
            Bytes::from_static(b"retained-payload"),
            hdr_retained,
            false,
        );
        // Simulate a retained announce whose pending_ihave batch was already
        // consumed, targeting BOTH a Wave-2 peer and a legacy peer.
        state.queue_retained_announce(msg_retained, &[wave2_id, legacy_id], now);
        state.consume_flushed_ihave_batch(&[msg_retained]);

        // Simulate a late_local_offer targeting the Wave-2 peer.
        let mut hdr_late = MessageHeader::new(topic, MessageKind::Eager, 10);
        hdr_late.msg_id = msg_late;
        state.cache_message(
            msg_late,
            Bytes::from_static(b"late-local-payload"),
            hdr_late,
            true,
        );
        state.eager_peers.insert(wave2_id);
        // The offer covers messages cached before its cutoff.
        state.queue_late_local_offer(wave2_id, now + Duration::from_secs(1));
    }

    let before_stats = local.wave2_stats();
    let frames_before_flush = local_tr.sent_frames().len();
    let mut rotation = LateOfferRotation::default();
    flush(&local, &mut rotation).await;

    let wave2_frames: Vec<Bytes> = local_tr
        .sent_frames()
        .into_iter()
        .skip(frames_before_flush)
        .filter(|(p, _, _)| *p == wave2_id)
        .map(|(_, _, b)| b)
        .collect();
    assert_eq!(
        wave2_frames.len(),
        2,
        "Wave-2 peer should receive both retained announce and late local offer"
    );
    let mut decoded_wave2_ids = HashSet::new();
    let mut wave2_total_bytes = 0usize;
    for frame in &wave2_frames {
        assert!(
            control_batch::is_control_batch(frame),
            "Wave-2 retained announce / late offer must be unsigned control batch, not signed ({} B)",
            frame.len()
        );
        wave2_total_bytes += frame.len();
        let batch = control_batch::decode_control_batch(frame).expect("decode unsigned batch");
        for op in batch.ops {
            if let control_batch::HopControlOp::IHave { topic: t, msg_ids } = op {
                assert_eq!(t, topic);
                decoded_wave2_ids.extend(msg_ids);
            }
        }
    }
    assert!(decoded_wave2_ids.contains(&msg_retained));
    assert!(decoded_wave2_ids.contains(&msg_late));
    assert!(
        wave2_total_bytes < 200,
        "two unsigned Wave-2 IHAVEs should be <200 B total (was {wave2_total_bytes} B)"
    );

    let after_stats = local.wave2_stats();
    assert_eq!(
        after_stats.unsigned_control_batches_sent - before_stats.unsigned_control_batches_sent,
        2
    );
    assert_eq!(
        after_stats.unsigned_control_bytes_sent - before_stats.unsigned_control_bytes_sent,
        wave2_total_bytes as u64
    );

    // Legacy peer in the same retained announce MUST still receive signed IHAVE.
    let legacy_frames: Vec<Bytes> = local_tr
        .sent_frames()
        .into_iter()
        .skip(frames_before_flush)
        .filter(|(p, _, _)| *p == legacy_id)
        .map(|(_, _, b)| b)
        .collect();
    assert_eq!(
        legacy_frames.len(),
        1,
        "legacy peer must receive signed IHAVE"
    );
    assert!(
        !control_batch::is_control_batch(&legacy_frames[0]),
        "legacy peer must NEVER receive unsigned control batch"
    );
    assert!(
        legacy_frames[0].len() > 3_000,
        "legacy signed IHAVE retains ML-DSA-65 signature (got {} B)",
        legacy_frames[0].len()
    );

    // A registered legacy-compat topic stays signed even for a Wave-2 peer.
    let spec = crate::compat::SignedKvTopic::new(
        "fixture/signed-ihave-registered",
        crate::compat::SignedKvFamily::Delta,
        1,
        [local_id],
    )
    .expect("spec");
    let registered = spec.topic();
    local.legacy_migration().register(spec).expect("register");
    {
        let mut topics = local.topics.write_topic(&registered).await;
        let state = topics
            .entry(registered)
            .or_insert_with(|| local.new_topic_state());
        let mut header = MessageHeader::new(registered, MessageKind::Eager, 10);
        header.msg_id = msg_retained;
        state.cache_message(
            msg_retained,
            Bytes::from_static(b"registered-payload"),
            header,
            false,
        );
        state.queue_retained_announce(msg_retained, &[wave2_id], now);
        state.consume_flushed_ihave_batch(&[msg_retained]);
    }
    let before_registered = local_tr.sent_frames().len();
    flush(&local, &mut rotation).await;
    let registered_frames: Vec<Bytes> = local_tr
        .sent_frames()
        .into_iter()
        .skip(before_registered)
        .map(|(_, _, b)| b)
        .collect();
    assert_eq!(registered_frames.len(), 1);
    assert!(!control_batch::is_control_batch(&registered_frames[0]));
    assert!(registered_frames[0].len() > 3_000);
}

/// Preserves `main`'s wire encoding in `flush_ihave_batches` on `Critical` and
/// `Bulk` topics when `CAP_PRIORITY_HINT_V1` is negotiated: unsigned control
/// frames (`IWANT`, retained-announce `IHAVE`, late-offer `IHAVE`) travel as
/// raw `control_batch` frames without the 7-byte priority hint prefix, while
/// signed legacy-compat `IHAVE`s continue through `wire_bytes_for_peers`.
#[tokio::test]
async fn flush_ihave_preserves_unhinted_encoding_for_critical_and_bulk_unsigned_control() {
    let local_key = test_signing_key();
    let local_id = local_key.peer_id();
    let wave2_key = test_signing_key();
    let wave2_id = wave2_key.peer_id();

    let local_tr = RecordingTransport::new(local_id);
    let wave2_tr = RecordingTransport::new(wave2_id);
    local_tr.set_connected_peer_ids(vec![wave2_id]);
    wave2_tr.set_connected_peer_ids(vec![local_id]);

    let local =
        PlumtreePubSub::new_with_task_control(local_id, Arc::clone(&local_tr), local_key, false);
    let wave2 =
        PlumtreePubSub::new_with_task_control(wave2_id, Arc::clone(&wave2_tr), wave2_key, false);

    let now = Instant::now();
    negotiate_wave2_pair(&local, &local_tr, &wave2, &wave2_tr, 1, now).await;
    assert!(
        local.peer_supports_cap(wave2_id, CAP_UNSIGNED_CONTROL_V1),
        "test precondition: CAP_UNSIGNED_CONTROL_V1 negotiated"
    );
    assert!(
        local.peer_supports_cap(wave2_id, CAP_PRIORITY_HINT_V1),
        "test precondition: CAP_PRIORITY_HINT_V1 negotiated"
    );

    let critical_topic = TopicId::new([0xC7; 32]);
    let bulk_topic = TopicId::new([0xB7; 32]);
    local
        .admission()
        .registry()
        .register(critical_topic, TopicPriority::Critical);
    local
        .admission()
        .registry()
        .register(bulk_topic, TopicPriority::Bulk);

    let crit_iwant_id = [0x11; 32];
    let crit_retained_id = [0x12; 32];
    let crit_late_id = [0x13; 32];
    let bulk_iwant_id = [0x21; 32];
    let bulk_retained_id = [0x22; 32];
    let bulk_late_id = [0x23; 32];

    for (topic, iwant_id, retained_id, late_id) in [
        (
            critical_topic,
            crit_iwant_id,
            crit_retained_id,
            crit_late_id,
        ),
        (bulk_topic, bulk_iwant_id, bulk_retained_id, bulk_late_id),
    ] {
        let mut topics = local.topics.write_topic(&topic).await;
        let state = topics
            .entry(topic)
            .or_insert_with(|| local.new_topic_state());

        // 1. Deferred IWANT (already existed as unsigned control on `main`).
        state.outstanding_iwants.insert(
            iwant_id,
            OutstandingIwant {
                peer: wave2_id,
                requested_at: now,
                retry_pending: true,
                failures: 0,
                retry_not_before: None,
            },
        );
        assert!(state.retain_deferred_iwant(wave2_id, &[iwant_id], now));

        // 2. Retained announce IHAVE (newly unsigned for Wave-2 peers).
        let mut hdr_retained = MessageHeader::new(topic, MessageKind::Eager, 10);
        hdr_retained.msg_id = retained_id;
        state.cache_message(
            retained_id,
            Bytes::from_static(b"retained-payload"),
            hdr_retained,
            false,
        );
        state.queue_retained_announce(retained_id, &[wave2_id], now);
        state.consume_flushed_ihave_batch(&[retained_id]);

        // 3. Late local offer IHAVE (newly unsigned for Wave-2 peers).
        let mut hdr_late = MessageHeader::new(topic, MessageKind::Eager, 10);
        hdr_late.msg_id = late_id;
        state.cache_message(
            late_id,
            Bytes::from_static(b"late-local-payload"),
            hdr_late,
            true,
        );
        state.eager_peers.insert(wave2_id);
        state.queue_late_local_offer(wave2_id, now + Duration::from_secs(1));
    }

    let before_stats = local.wave2_stats();
    let frames_before = local_tr.sent_frames().len();
    let mut rotation = LateOfferRotation::default();
    flush(&local, &mut rotation).await;

    let sent_frames: Vec<Bytes> = local_tr
        .sent_frames()
        .into_iter()
        .skip(frames_before)
        .filter(|(p, _, _)| *p == wave2_id)
        .map(|(_, _, b)| b)
        .collect();
    assert_eq!(
        sent_frames.len(),
        6,
        "expected 3 unsigned control frames on Critical and 3 on Bulk"
    );

    let expected_ops = vec![
        control_batch::HopControlOp::IWant {
            topic: critical_topic,
            msg_ids: vec![crit_iwant_id],
        },
        control_batch::HopControlOp::IHave {
            topic: critical_topic,
            msg_ids: vec![crit_retained_id],
        },
        control_batch::HopControlOp::IHave {
            topic: critical_topic,
            msg_ids: vec![crit_late_id],
        },
        control_batch::HopControlOp::IWant {
            topic: bulk_topic,
            msg_ids: vec![bulk_iwant_id],
        },
        control_batch::HopControlOp::IHave {
            topic: bulk_topic,
            msg_ids: vec![bulk_retained_id],
        },
        control_batch::HopControlOp::IHave {
            topic: bulk_topic,
            msg_ids: vec![bulk_late_id],
        },
    ];
    let expected_wire_set: HashSet<Bytes> = expected_ops
        .into_iter()
        .map(|op| control_batch::encode_control_batch(vec![op]).expect("encode expected op"))
        .collect();

    let wave2_session_from_local = wave2_tr
        .authenticated_session(local_id)
        .expect("wave2 authenticated session for local");
    let mut observed_wire_set: HashSet<Bytes> = HashSet::new();
    let mut total_wire_bytes = 0usize;
    for frame in &sent_frames {
        assert!(
            !key_cache::has_priority_hint(frame),
            "unsigned control frame from flush_ihave_batches must NOT carry a 7-byte priority hint"
        );
        assert!(
            control_batch::is_control_batch(frame),
            "unsigned control frame must start directly with control-batch magic"
        );
        assert!(
            expected_wire_set.contains(frame),
            "wire bytes must match exact unhinted control_batch encoding"
        );
        total_wire_bytes += frame.len();
        observed_wire_set.insert(frame.clone());
        // Receiver must accept every unhinted unsigned control frame end-to-end.
        wave2
            .handle_authenticated_message(wave2_session_from_local, frame.clone())
            .await
            .expect("Wave-2 receiver must accept unhinted unsigned control frame");
    }
    assert_eq!(observed_wire_set, expected_wire_set);

    let after_stats = local.wave2_stats();
    assert_eq!(
        after_stats.unsigned_control_batches_sent - before_stats.unsigned_control_batches_sent,
        6
    );
    assert_eq!(
        after_stats.unsigned_control_bytes_sent - before_stats.unsigned_control_bytes_sent,
        total_wire_bytes as u64
    );

    // Signed path check: a registered legacy-compat Critical topic stays signed
    // and still passes through `wire_bytes_for_peers` (preserving `main`'s
    // signed encoding with the negotiated priority hint).
    let spec = crate::compat::SignedKvTopic::new(
        "fixture/signed-ihave-critical-hint",
        crate::compat::SignedKvFamily::Delta,
        1,
        [local_id],
    )
    .expect("spec");
    let registered_critical = spec.topic();
    local.legacy_migration().register(spec).expect("register");
    local
        .admission()
        .registry()
        .register(registered_critical, TopicPriority::Critical);
    {
        let mut topics = local.topics.write_topic(&registered_critical).await;
        let state = topics
            .entry(registered_critical)
            .or_insert_with(|| local.new_topic_state());
        let mut hdr = MessageHeader::new(registered_critical, MessageKind::Eager, 10);
        hdr.msg_id = crit_retained_id;
        state.cache_message(
            crit_retained_id,
            Bytes::from_static(b"registered-critical"),
            hdr,
            false,
        );
        state.queue_retained_announce(crit_retained_id, &[wave2_id], now);
        state.consume_flushed_ihave_batch(&[crit_retained_id]);
    }
    let before_reg = local_tr.sent_frames().len();
    flush(&local, &mut rotation).await;
    let reg_frames: Vec<Bytes> = local_tr
        .sent_frames()
        .into_iter()
        .skip(before_reg)
        .filter(|(p, _, _)| *p == wave2_id)
        .map(|(_, _, b)| b)
        .collect();
    assert_eq!(reg_frames.len(), 1);
    assert!(
        key_cache::has_priority_hint(&reg_frames[0]),
        "signed Critical IHAVE to CAP_PRIORITY_HINT_V1 peer retains wire_bytes_for_peers priority hint"
    );
    let (stripped_priority, inner) =
        key_cache::strip_priority_hint(&reg_frames[0]).expect("strip priority hint");
    assert_eq!(stripped_priority, Some(TopicPriority::Critical));
    assert!(!control_batch::is_control_batch(inner));
    assert!(
        reg_frames[0].len() > 3_000,
        "registered legacy-compat IHAVE remains signed"
    );
}

#[tokio::test]
async fn flush_ihave_excludes_advertising_legacy_peers_and_caps_normal_bulk_lazy_fanout() {
    let local_key = test_signing_key();
    let local_id = local_key.peer_id();
    let transport = RecordingTransport::new(local_id);

    // Replicate M5's 41-lazy-peer mesh: 38 Wave-2 peers + 3 genuine legacy SG76 peers.
    let wave2_peers: Vec<PeerId> = (1..=38).map(|i| test_peer_id(100 + i)).collect();
    let legacy_peers: Vec<PeerId> = (1..=3).map(|i| test_peer_id(200 + i)).collect();
    let all_peers: Vec<PeerId> = wave2_peers
        .iter()
        .chain(legacy_peers.iter())
        .copied()
        .collect();
    transport.set_connected_peer_ids(all_peers.clone());

    let pubsub =
        PlumtreePubSub::new_with_task_control(local_id, Arc::clone(&transport), local_key, false);
    let now = Instant::now();
    for &p in &wave2_peers {
        setup_wave2_session(&pubsub, &transport, p, 1, now);
    }
    for &p in &legacy_peers {
        setup_legacy_sg76_session(&pubsub, &transport, p, 1, now);
    }

    // 1. Sender/advertiser exclusion on Critical topic: excluded legacy peer is
    // skipped while the other two legacy peers still receive signed IHAVEs.
    let critical_topic = TopicId::new([0xC1; 32]);
    pubsub
        .admission()
        .registry()
        .register(critical_topic, TopicPriority::Critical);
    let crit_msg = [0xAA; 32];
    {
        let mut topics = pubsub.topics.write_topic(&critical_topic).await;
        let state = topics
            .entry(critical_topic)
            .or_insert_with(|| pubsub.new_topic_state());
        for &p in &all_peers {
            state.lazy_peers.insert(p);
        }
        state.exclude_peer_from_ihave(crit_msg, legacy_peers[0], now);
        state.push_pending_ihave(crit_msg);
    }

    let mut rotation = LateOfferRotation {
        skip_normal_bulk_lazy: true,
        ..LateOfferRotation::default()
    };
    flush(&pubsub, &mut rotation).await;

    let crit_sent_legacy: Vec<PeerId> = transport
        .sent_frames()
        .into_iter()
        .filter(|(p, _, _)| legacy_peers.contains(p))
        .map(|(p, _, _)| p)
        .collect();
    assert!(
        !crit_sent_legacy.contains(&legacy_peers[0]),
        "excluded legacy peer must NOT receive a redundant signed IHAVE back"
    );
    assert!(
        crit_sent_legacy.contains(&legacy_peers[1]) && crit_sent_legacy.contains(&legacy_peers[2]),
        "non-excluded legacy peers on Critical topic must still receive signed IHAVE on 100 ms tick"
    );

    // 2. Normal/Bulk topic: 300 ms coalesce deferral on non-300ms ticks +
    // WAVE2_D_LAZY_CAP (6 / 41) proportional rotating sampling across 100 msgs.
    let normal_topic = TopicId::new([0xB1; 32]);
    let mut deferred_msg = [0u8; 32];
    deferred_msg[0] = 0xFD;
    {
        let mut topics = pubsub.topics.write_topic(&normal_topic).await;
        let state = topics
            .entry(normal_topic)
            .or_insert_with(|| pubsub.new_topic_state());
        for &p in &all_peers {
            state.lazy_peers.insert(p);
        }
    }
    queue_ihave(&pubsub, normal_topic, deferred_msg, &wave2_peers).await;

    let before_deferred_count = transport.sent_frames().len();
    rotation.skip_normal_bulk_lazy = true;
    flush(&pubsub, &mut rotation).await;
    assert_eq!(
        transport.sent_frames().len(),
        before_deferred_count,
        "Normal/Bulk legacy lazy peers must wait for the 300 ms coalesced tick"
    );
    assert_eq!(
        pending_ids(&pubsub, normal_topic).await,
        [deferred_msg],
        "a skipped tick must keep the batch pending"
    );

    // Now drive 100 Normal/Bulk messages through the 300 ms flush tick and
    // measure signed IHAVE frames & bytes vs the uncapped 300-frame baseline.
    rotation.skip_normal_bulk_lazy = false;
    flush(&pubsub, &mut rotation).await;
    assert!(
        pending_ids(&pubsub, normal_topic).await.is_empty(),
        "the coalesced tick must hand off and consume the deferred batch"
    );
    let baseline_frames_before = transport.sent_frames().len();
    for i in 0u8..100 {
        let mut id = [0u8; 32];
        id[0] = i;
        id[1] = 0x55;
        queue_ihave(&pubsub, normal_topic, id, &wave2_peers).await;
        flush(&pubsub, &mut rotation).await;
        assert!(pending_ids(&pubsub, normal_topic).await.is_empty());
    }

    let sent_after: Vec<(PeerId, usize)> = transport
        .sent_frames()
        .into_iter()
        .skip(baseline_frames_before)
        .filter(|(p, _, _)| legacy_peers.contains(p))
        .map(|(p, _, b)| (p, b.len()))
        .collect();
    let total_legacy_frames = sent_after.len();
    let total_legacy_bytes: usize = sent_after.iter().map(|(_, len)| *len).sum();
    let per_legacy_counts: Vec<usize> = legacy_peers
        .iter()
        .map(|lp| sent_after.iter().filter(|(p, _)| p == lp).count())
        .collect();

    // Uncapped baseline: 100 msgs * 3 legacy peers = 300 signed frames (~1,045,800 B).
    // With WAVE2_D_LAZY_CAP = 6 out of 41 lazy peers, expected is ~44 frames (~153 KB).
    assert!(
        total_legacy_frames > 0 && total_legacy_frames <= 80,
        "expected ~44 signed frames (vs 300 uncapped), got {total_legacy_frames} ({total_legacy_bytes} B)"
    );
    assert!(
        sent_after.iter().all(|(_, len)| *len > 3_000),
        "legacy peers must still receive signed IHAVEs"
    );
    for (idx, count) in per_legacy_counts.iter().enumerate() {
        assert!(
            *count > 0,
            "legacy peer #{idx} must still receive rotating signed IHAVEs (got 0)"
        );
    }
    eprintln!(
        "XX-316 P0 #4 deterministic Normal/Bulk 41-lazy-peer benchmark (100 msgs, 3 legacy SG76 peers): \
         uncapped_before=300 frames (~{} B), capped_after={} frames ({} B, per_legacy={:?})",
        300 * 3_486,
        total_legacy_frames,
        total_legacy_bytes,
        per_legacy_counts,
    );
}
