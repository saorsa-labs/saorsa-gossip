//! 0.7.11: locally refused topics (`set_refused_topic_filter`), the
//! rate-limited wire PRUNE they emit, the sender-side remote-PRUNE IHAVE
//! backoff, and unsigned retained / late-offer IHAVEs for Wave-2 peers.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::tests::{key_cache_eager, test_peer_id, test_signing_key, RecordingTransport};
use super::wave1_136_tests::negotiate_wave2_pair;
use super::*;

type Node = PlumtreePubSub<RecordingTransport>;

fn node() -> (Node, Arc<RecordingTransport>) {
    let key = test_signing_key();
    let tr = RecordingTransport::new(key.peer_id());
    let node = PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&tr), key, false);
    (node, tr)
}

fn session(peer: PeerId) -> saorsa_gossip_transport::AuthenticatedSession {
    saorsa_gossip_transport::AuthenticatedSession {
        peer,
        generation: 1,
    }
}

/// Inner frame bytes with any hop-local priority hint removed.
fn inner(frame: &Bytes) -> Option<&[u8]> {
    key_cache::strip_priority_hint(frame)
        .ok()
        .map(|(_, rest)| rest)
}

/// Frames sent to `peer` after index `since` that carry `topic`
/// (signed frames by header, unsigned control batches by any op).
fn topic_frames_to(
    tr: &RecordingTransport,
    peer: PeerId,
    topic: TopicId,
    since: usize,
) -> Vec<Bytes> {
    tr.sent_frames()[since..]
        .iter()
        .filter(|(to, _, _)| *to == peer)
        .filter(|(_, _, frame)| {
            let Some(bytes) = inner(frame) else {
                return false;
            };
            if control_batch::is_control_batch(bytes) {
                control_batch::decode_control_batch(bytes)
                    .is_ok_and(|batch| batch.ops.iter().any(|op| op.topic() == topic))
            } else {
                key_cache::inspect_header(bytes)
                    .is_ok_and(|(header, reserved)| !reserved && header.topic == topic)
            }
        })
        .map(|(_, _, frame)| frame.clone())
        .collect()
}

/// Unsigned control-batch ops sent to `peer` after `since`.
fn control_ops_to(
    tr: &RecordingTransport,
    peer: PeerId,
    since: usize,
) -> Vec<control_batch::HopControlOp> {
    tr.sent_frames()[since..]
        .iter()
        .filter(|(to, _, _)| *to == peer)
        .filter_map(|(_, _, frame)| {
            let bytes = inner(frame)?;
            control_batch::is_control_batch(bytes)
                .then(|| control_batch::decode_control_batch(bytes).ok())
                .flatten()
        })
        .flat_map(|batch| batch.ops)
        .collect()
}

/// Signed (non-control-batch) frames of `kind` for `topic` sent to `peer` after `since`.
fn signed_kind_to(
    tr: &RecordingTransport,
    peer: PeerId,
    topic: TopicId,
    kind: MessageKind,
    since: usize,
) -> usize {
    tr.sent_frames()[since..]
        .iter()
        .filter(|(to, _, _)| *to == peer)
        .filter(|(_, _, frame)| {
            inner(frame).is_some_and(|bytes| {
                !control_batch::is_control_batch(bytes)
                    && key_cache::inspect_header(bytes).is_ok_and(|(header, reserved)| {
                        !reserved && header.topic == topic && header.kind == kind
                    })
            })
        })
        .count()
}

fn signed_frame(from: &Node, topic: TopicId, kind: MessageKind, payload: Vec<u8>) -> Bytes {
    let payload = Bytes::from(payload);
    let mut header = MessageHeader {
        version: 1,
        payload_hash: None,
        created_at_secs: None,
        topic,
        msg_id: [0x77; 32],
        kind,
        hop: 0,
        ttl: 10,
    };
    header.seal_payload_hash(Some(payload.as_ref()));
    let msg = GossipMessage {
        signature: from.sign_message(&header),
        public_key: from.signing_key.public_key().to_vec(),
        header,
        payload: Some(payload),
    };
    postcard::to_stdvec(&msg).expect("frame").into()
}

fn eager_wire(topic: TopicId, id: u8) -> Bytes {
    let author = test_signing_key();
    postcard::to_stdvec(&key_cache_eager(&author, topic, id, b"refused-topic-frame"))
        .expect("wire")
        .into()
}

/// Confirm a session with `peer` on `node` that negotiated only `caps`.
fn grant_partial_caps(node: &Node, tr: &RecordingTransport, peer: PeerId, caps: u64, now: Instant) {
    tr.set_session(peer, 1);
    let mut kc = node.key_cache.lock().expect("kc");
    let s = session(peer);
    kc.observe_session(s, now);
    let hello = kc.next_control(s, now).expect("hello");
    kc.control_result(s, &hello, true);
    kc.received_hello(s);
    let confirm = kc.next_control(s, now).expect("caps");
    kc.control_result(s, &confirm, true);
    kc.received_capabilities(s, caps, Some(key_cache::LOCAL_WAVE2_CAPS))
        .expect("partial caps");
}

async fn set_eager(node: &Node, topic: TopicId, peers: &[PeerId]) {
    let mut guard = node.topics.write_topic(&topic).await;
    let state = guard.entry(topic).or_insert_with(|| node.new_topic_state());
    state.eager_peers.extend(peers.iter().copied());
}

async fn flush_signed_ihaves(node: &Node, rotation: &mut LateOfferRotation) {
    PlumtreePubSub::flush_ihave_batches(
        &node.topics,
        &node.transport,
        &node.signing_key,
        &node.stage_stats,
        &node.outbound_budgets,
        IhaveFlushEnv {
            send_path: &node.send_path_context(),
            egress_limiter: &node.egress_limiter,
            late_rotation: rotation,
        },
    )
    .await;
}

/// Sender `s` and refusing receiver `r` with a negotiated Wave-2 session.
async fn wave2_pair(
    now: Instant,
) -> (Node, Arc<RecordingTransport>, Node, Arc<RecordingTransport>) {
    let (s, s_tr) = node();
    let (r, r_tr) = node();
    negotiate_wave2_pair(&s, &s_tr, &r, &r_tr, 1, now).await;
    assert!(r.peer_supports_cap(s.peer_id, key_cache::CAP_WIRE_PRUNE_GRAFT));
    assert!(s.peer_supports_cap(r.peer_id, key_cache::CAP_UNSIGNED_CONTROL_V1));
    (s, s_tr, r, r_tr)
}

/// Receiver refuses `bus`, answers the sender's EAGER with one unsigned
/// PRUNE, and returns that PRUNE frame.
async fn refuse_and_capture_prune(
    s: &Node,
    r: &Node,
    r_tr: &RecordingTransport,
    bus: TopicId,
) -> Bytes {
    let r_before = r_tr.sent_frames().len();
    r.handle_authenticated_message(session(s.peer_id), eager_wire(bus, 1))
        .await
        .expect("refused EAGER is dropped, not an error");
    let prunes = topic_frames_to(r_tr, s.peer_id, bus, r_before);
    assert_eq!(
        prunes.len(),
        1,
        "exactly one wire PRUNE for the refused topic"
    );
    prunes[0].clone()
}

// (a) A refusing node PRUNEs the sender, which then stops EAGER and IHAVE for
// that topic to it; refused IHAVE/AE (signed and unsigned) cost nothing.
#[tokio::test]
async fn refused_topic_eager_prunes_sender_and_sender_stops_eager_and_ihave() {
    let now = Instant::now();
    let (s, s_tr, r, r_tr) = wave2_pair(now).await;
    let c = test_peer_id(0xc1);
    let bus = TopicId::new([0xb5; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));
    set_eager(&s, bus, &[r.peer_id, c]).await;

    let verifies_before = r.verify_by_kind_stats();
    let prune = refuse_and_capture_prune(&s, &r, &r_tr, bus).await;
    assert_eq!(
        r.verify_by_kind_stats(),
        verifies_before,
        "refused EAGER must spend zero ML-DSA verifications"
    );
    assert!(
        r.topics.read_topic(&bus).await.get(&bus).is_none(),
        "refused EAGER (and the PRUNE send) must not create TopicState"
    );
    assert!(
        prune.len() < 64,
        "unsigned PRUNE is tiny, got {} B",
        prune.len()
    );
    let ops = control_batch::decode_control_batch(inner(&prune).expect("frame"))
        .expect("decode")
        .ops;
    assert_eq!(ops, vec![control_batch::HopControlOp::Prune { topic: bus }]);
    let stats = r.wave2_stats();
    assert_eq!(stats.refused_topic_prune_sent, 1);
    assert_eq!(stats.wire_prune_sent, 1);
    assert_eq!(stats.refused_topic_dropped, 1);

    // The sender honours the existing wire PRUNE: eager -> lazy + backoffs.
    s.handle_authenticated_message(session(r.peer_id), prune)
        .await
        .expect("sender accepts PRUNE");
    {
        let guard = s.topics.read_topic(&bus).await;
        let state = guard.get(&bus).expect("sender topic");
        assert!(!state.eager_peers.contains(&r.peer_id));
        assert!(state.lazy_peers.contains(&r.peer_id));
        assert!(state.prune_backoff.contains_key(&r.peer_id));
        assert!(state.remote_prune_suppressed_at(r.peer_id, Instant::now()));
        assert!(state.eager_peers.contains(&c), "other eager peer untouched");
    }

    // Subsequent publish: zero EAGER to the refusing peer, still to c.
    let s_before = s_tr.sent_frames().len();
    s.publish(bus, Bytes::from_static(b"after-prune"))
        .await
        .expect("publish");
    assert!(
        topic_frames_to(&s_tr, r.peer_id, bus, s_before).is_empty(),
        "sender must stop EAGER forwarding of the refused topic"
    );
    assert!(!topic_frames_to(&s_tr, c, bus, s_before).is_empty());

    // Lazy IHAVE paths (Wave-2 unsigned and signed flush) skip the peer
    // during its backoff, and pending_ihave still drains.
    s.drive_wave2_flush_at(Instant::now(), true, 1).await;
    let mut rotation = LateOfferRotation::default();
    flush_signed_ihaves(&s, &mut rotation).await;
    assert!(
        topic_frames_to(&s_tr, r.peer_id, bus, s_before).is_empty(),
        "no IHAVE to a peer inside its remote PRUNE backoff"
    );
    assert!(s
        .topics
        .read_topic(&bus)
        .await
        .get(&bus)
        .expect("topic")
        .pending_ihave
        .is_empty());

    // Refused IHAVE / AE (unsigned and signed) to the receiver: zero verify,
    // zero TopicState, zero GRAFT timers, zero IWANT.
    let ids = vec![[0x42; 32]];
    let unsigned = control_batch::encode_control_batch(vec![
        control_batch::HopControlOp::IHave {
            topic: bus,
            msg_ids: ids.clone(),
        },
        control_batch::HopControlOp::AntiEntropyDigest {
            topic: bus,
            msg_ids: ids.clone(),
        },
    ])
    .expect("encode");
    let signed_ihave = signed_frame(
        &s,
        bus,
        MessageKind::IHave,
        postcard::to_stdvec(&ids).expect("ids"),
    );
    let signed_ae = signed_frame(
        &s,
        bus,
        MessageKind::AntiEntropy,
        postcard::to_stdvec(&AntiEntropyPayload::Digest {
            msg_ids: ids.clone(),
        })
        .expect("ae"),
    );
    let r_before = r_tr.sent_frames().len();
    for frame in [unsigned, signed_ihave, signed_ae] {
        r.handle_authenticated_message(session(s.peer_id), frame)
            .await
            .expect("refused control is ignored");
    }
    assert_eq!(r.verify_by_kind_stats(), verifies_before);
    assert!(r.topics.read_topic(&bus).await.get(&bus).is_none());
    assert_eq!(r.wave2_stats().graft_timer_armed, 0);
    assert!(
        r_tr.sent_frames()[r_before..]
            .iter()
            .all(|(to, _, _)| *to != s.peer_id),
        "refused IHAVE/AE must not trigger IWANT or any reply"
    );

    // GRAFT and IWANT from the peer each clear the sender-side suppression.
    let graft = control_batch::encode_control_batch(vec![control_batch::HopControlOp::Graft {
        topic: bus,
        msg_id: None,
    }])
    .expect("graft");
    s.handle_authenticated_message(session(r.peer_id), graft)
        .await
        .expect("graft");
    assert!(!s
        .topics
        .read_topic(&bus)
        .await
        .get(&bus)
        .expect("topic")
        .remote_prune_backoff
        .contains_key(&r.peer_id));
    {
        let mut guard = s.topics.write_topic(&bus).await;
        let state = guard.get_mut(&bus).expect("topic");
        state
            .remote_prune_backoff
            .insert(r.peer_id, Instant::now() + DUPLICATE_PRUNE_BACKOFF);
    }
    let iwant = control_batch::encode_control_batch(vec![control_batch::HopControlOp::IWant {
        topic: bus,
        msg_ids: vec![[0x43; 32]],
    }])
    .expect("iwant");
    s.handle_authenticated_message(session(r.peer_id), iwant)
        .await
        .expect("iwant");
    assert!(!s
        .topics
        .read_topic(&bus)
        .await
        .get(&bus)
        .expect("topic")
        .remote_prune_backoff
        .contains_key(&r.peer_id));
}

// (b) Refusing one topic never affects another topic's mesh or delivery.
#[tokio::test]
async fn refused_topic_prune_leaves_other_topics_unaffected() {
    let now = Instant::now();
    let (s, s_tr, r, r_tr) = wave2_pair(now).await;
    let c = test_peer_id(0xc2);
    let bus = TopicId::new([0xb6; 32]);
    let inbox = TopicId::new([0x1b; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));
    set_eager(&s, bus, &[r.peer_id, c]).await;
    set_eager(&s, inbox, &[r.peer_id, c]).await;
    set_eager(&r, inbox, &[s.peer_id]).await;

    let prune = refuse_and_capture_prune(&s, &r, &r_tr, bus).await;
    s.handle_authenticated_message(session(r.peer_id), prune)
        .await
        .expect("prune");

    {
        let guard = s.topics.read_topic(&inbox).await;
        let state = guard.get(&inbox).expect("inbox");
        assert!(
            state.eager_peers.contains(&r.peer_id),
            "inbox mesh untouched"
        );
        assert!(!state.remote_prune_backoff.contains_key(&r.peer_id));
    }
    let s_before = s_tr.sent_frames().len();
    s.publish(inbox, Bytes::from_static(b"dm"))
        .await
        .expect("publish inbox");
    assert!(
        !topic_frames_to(&s_tr, r.peer_id, inbox, s_before).is_empty(),
        "inbox EAGER still delivered to the peer that refused bus"
    );

    // The receiver still accepts inbox EAGER and sends no PRUNE for it.
    let r_before = r_tr.sent_frames().len();
    let prunes_before = r.wave2_stats().wire_prune_sent;
    r.handle_authenticated_message(session(s.peer_id), eager_wire(inbox, 9))
        .await
        .expect("inbox eager");
    assert!(r
        .topics
        .read_topic(&inbox)
        .await
        .get(&inbox)
        .expect("inbox")
        .cached_message_ids()
        .contains(&[9; 32]));
    assert_eq!(r.wave2_stats().wire_prune_sent, prunes_before);
    assert!(topic_frames_to(&r_tr, s.peer_id, bus, r_before).is_empty());
}

// (c) One PRUNE per (topic, peer) per backoff window; per-peer cap of 16
// distinct topics per window; other peers' quota is independent.
#[tokio::test]
async fn refused_topic_prune_is_rate_limited_per_topic_and_per_peer() {
    let now = Instant::now();
    let (s, _s_tr, r, r_tr) = wave2_pair(now).await;
    let (p2, p2_tr) = node();
    negotiate_wave2_pair(&r, &r_tr, &p2, &p2_tr, 1, now).await;
    let inbox = TopicId::new([0x1c; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic != inbox)));
    let bus = TopicId::new([0xb7; 32]);

    let r_before = r_tr.sent_frames().len();
    for id in 1..=10u8 {
        r.handle_authenticated_message(session(s.peer_id), eager_wire(bus, id))
            .await
            .expect("refused eager");
    }
    assert_eq!(
        topic_frames_to(&r_tr, s.peer_id, bus, r_before).len(),
        1,
        "10 refused EAGERs inside 10 s emit exactly one PRUNE"
    );
    assert_eq!(r.wave2_stats().refused_topic_prune_sent, 1);
    assert_eq!(r.wave2_stats().refused_topic_dropped, 10);

    // After the backoff window the next refused EAGER earns a fresh PRUNE.
    let later = Instant::now() + DUPLICATE_PRUNE_BACKOFF + Duration::from_secs(1);
    r.prune_refused_topic_sender_at(bus, s.peer_id, later).await;
    assert_eq!(r.wave2_stats().refused_topic_prune_sent, 2);
    r.prune_refused_topic_sender_at(bus, s.peer_id, later).await;
    assert_eq!(r.wave2_stats().refused_topic_prune_sent, 2);

    // Spray 32 distinct refused topics from one peer: capped at 16.
    let spray_at = later + DUPLICATE_PRUNE_BACKOFF * 3;
    for i in 0..32u8 {
        let topic = TopicId::new([0xd0 ^ i; 32]);
        r.prune_refused_topic_sender_at(topic, s.peer_id, spray_at)
            .await;
    }
    assert_eq!(
        r.wave2_stats().refused_topic_prune_sent,
        2 + u64::from(MAX_REFUSED_PRUNES_PER_PEER_PER_WINDOW)
    );
    for i in 0..32u8 {
        let topic = TopicId::new([0xd0 ^ i; 32]);
        assert!(
            r.topics.read_topic(&topic).await.get(&topic).is_none(),
            "refused-topic PRUNE must never create TopicState"
        );
    }
    // A second honest peer's quota is untouched by the first peer's spray.
    r.prune_refused_topic_sender_at(TopicId::new([0xd0; 32]), p2.peer_id, spray_at)
        .await;
    assert_eq!(
        r.wave2_stats().refused_topic_prune_sent,
        3 + u64::from(MAX_REFUSED_PRUNES_PER_PEER_PER_WINDOW)
    );
}

#[test]
fn refused_prune_limiter_memory_is_bounded() {
    let now = Instant::now();
    let mut limiter = RefusedPruneLimiter::default();
    for i in 0..(MAX_REFUSED_PRUNE_PEERS + 50) {
        let mut raw = [0u8; 32];
        raw[..8].copy_from_slice(&(i as u64).to_le_bytes());
        assert!(limiter.claim(TopicId::new([1; 32]), PeerId::new(raw), now));
    }
    assert!(limiter.peers.len() <= MAX_REFUSED_PRUNE_PEERS);

    let peer = test_peer_id(0xee);
    for window in 0..4u32 {
        let at = now + DUPLICATE_PRUNE_BACKOFF * (window + 1);
        for i in 0..16u8 {
            let topic = TopicId::new([(window as u8).wrapping_mul(16).wrapping_add(i); 32]);
            assert!(limiter.claim(topic, peer, at));
        }
    }
    let state = limiter.peers.get(&peer).expect("peer state");
    assert!(state.by_topic.len() <= MAX_REFUSED_PRUNE_TOPICS_PER_PEER);
}

// (d) Retained-announce and late-offer IHAVEs: unsigned control batch for
// Wave-2 peers, signed for legacy peers and registered ADR-013 topics.
#[tokio::test]
async fn retained_and_late_ihaves_are_unsigned_for_wave2_and_signed_for_legacy() {
    let now = Instant::now();
    let (host, host_tr) = node();
    let (w2, w2_tr) = node();
    let (legacy, legacy_tr) = node();
    legacy.set_wave2_capabilities_enabled(false);
    negotiate_wave2_pair(&host, &host_tr, &w2, &w2_tr, 1, now).await;
    negotiate_wave2_pair(&host, &host_tr, &legacy, &legacy_tr, 1, now).await;
    assert!(host.transport.supports_unsigned_control_v1(w2.peer_id));
    assert!(!host.transport.supports_unsigned_control_v1(legacy.peer_id));

    let cache_local = |state: &mut TopicState, topic: TopicId, body: &'static [u8]| {
        let payload = Bytes::from_static(body);
        let mut header = MessageHeader::new(topic, MessageKind::Eager, 10);
        header.seal_payload_hash(Some(&payload));
        let id = header.msg_id;
        state.cache_message(id, payload, header, true);
        id
    };

    // Retained announce.
    let topic = TopicId::new([0xa1; 32]);
    let id = {
        let mut guard = host.topics.write_topic(&topic).await;
        let state = guard.entry(topic).or_insert_with(|| host.new_topic_state());
        let id = cache_local(state, topic, b"retained");
        state.queue_lazy_withheld(id, &[w2.peer_id, legacy.peer_id], false);
        let entry = state
            .lazy_withheld
            .iter_mut()
            .find(|entry| entry.msg_id == id)
            .expect("entry");
        entry.retain_until = Some(now + Duration::from_secs(10));
        assert!(state.retained_announce_work().is_some());
        id
    };
    let before = host_tr.sent_frames().len();
    let unsigned_before = host.wave2_stats().unsigned_control_batches_sent;
    let mut rotation = LateOfferRotation::default();
    flush_signed_ihaves(&host, &mut rotation).await;
    let w2_ops = control_ops_to(&host_tr, w2.peer_id, before);
    assert_eq!(
        w2_ops,
        vec![control_batch::HopControlOp::IHave {
            topic,
            msg_ids: vec![id]
        }]
    );
    assert_eq!(
        signed_kind_to(&host_tr, w2.peer_id, topic, MessageKind::IHave, before),
        0
    );
    let w2_frame = &topic_frames_to(&host_tr, w2.peer_id, topic, before)[0];
    assert!(
        w2_frame.len() < 128,
        "unsigned retained IHAVE is {} B",
        w2_frame.len()
    );
    assert_eq!(
        signed_kind_to(&host_tr, legacy.peer_id, topic, MessageKind::IHave, before),
        1
    );
    assert!(control_ops_to(&host_tr, legacy.peer_id, before).is_empty());
    assert!(host.wave2_stats().unsigned_control_batches_sent > unsigned_before);
    assert!(host
        .topics
        .read_topic(&topic)
        .await
        .get(&topic)
        .expect("topic")
        .retained_announce_work()
        .is_none());

    // Late local offer.
    let late_topic = TopicId::new([0xa2; 32]);
    let late_id = {
        let mut guard = host.topics.write_topic(&late_topic).await;
        let state = guard
            .entry(late_topic)
            .or_insert_with(|| host.new_topic_state());
        let id = cache_local(state, late_topic, b"late");
        let at = Instant::now();
        state.queue_late_local_offer(w2.peer_id, at);
        state.queue_late_local_offer(legacy.peer_id, at);
        assert_eq!(state.late_local_offers.len(), 2);
        id
    };
    let before = host_tr.sent_frames().len();
    flush_signed_ihaves(&host, &mut rotation).await;
    assert_eq!(
        control_ops_to(&host_tr, w2.peer_id, before),
        vec![control_batch::HopControlOp::IHave {
            topic: late_topic,
            msg_ids: vec![late_id]
        }]
    );
    assert_eq!(
        signed_kind_to(&host_tr, w2.peer_id, late_topic, MessageKind::IHave, before),
        0
    );
    assert_eq!(
        signed_kind_to(
            &host_tr,
            legacy.peer_id,
            late_topic,
            MessageKind::IHave,
            before
        ),
        1
    );

    // Registered ADR-013 topic: stays signed even for a Wave-2 peer.
    let reg_spec = crate::compat::SignedKvTopic::new(
        "fixture/refused-topic-reg",
        crate::compat::SignedKvFamily::Delta,
        1,
        [host.peer_id],
    )
    .expect("reg spec");
    let reg_topic = reg_spec.topic();
    host.legacy_migration()
        .register(reg_spec)
        .expect("register");
    {
        let mut guard = host.topics.write_topic(&reg_topic).await;
        let state = guard
            .entry(reg_topic)
            .or_insert_with(|| host.new_topic_state());
        let id = cache_local(state, reg_topic, b"registered");
        state.queue_lazy_withheld(id, &[w2.peer_id], false);
        let entry = state
            .lazy_withheld
            .iter_mut()
            .find(|entry| entry.msg_id == id)
            .expect("entry");
        entry.retain_until = Some(now + Duration::from_secs(10));
    }
    let before = host_tr.sent_frames().len();
    flush_signed_ihaves(&host, &mut rotation).await;
    let reg_frames = topic_frames_to(&host_tr, w2.peer_id, reg_topic, before);
    assert!(!reg_frames.is_empty(), "registered topic still advertised");
    assert!(
        control_ops_to(&host_tr, w2.peer_id, before).is_empty(),
        "registered ADR-013 topic must never use the unsigned control batch"
    );
}

// (e) Peers without CAP_WIRE_PRUNE_GRAFT (legacy, partial caps) and
// unauthenticated ingress get nothing new on the wire.
#[tokio::test]
async fn refused_topic_sends_nothing_to_peers_without_prune_capability() {
    let now = Instant::now();
    let (r, r_tr) = node();
    let (legacy, legacy_tr) = node();
    legacy.set_wave2_capabilities_enabled(false);
    negotiate_wave2_pair(&r, &r_tr, &legacy, &legacy_tr, 1, now).await;
    let (w2, w2_tr) = node();
    negotiate_wave2_pair(&r, &r_tr, &w2, &w2_tr, 1, now).await;
    let bus = TopicId::new([0xb8; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));

    // Partial-caps peer: CAP_UNSIGNED_CONTROL_V1 only, no CAP_WIRE_PRUNE_GRAFT.
    let partial = test_signing_key().peer_id();
    grant_partial_caps(&r, &r_tr, partial, key_cache::CAP_UNSIGNED_CONTROL_V1, now);
    assert!(!r.peer_supports_cap(partial, key_cache::CAP_WIRE_PRUNE_GRAFT));
    assert!(!r.peer_supports_cap(legacy.peer_id, key_cache::CAP_WIRE_PRUNE_GRAFT));

    let before = r_tr.sent_frames().len();
    r.handle_authenticated_message(session(legacy.peer_id), eager_wire(bus, 1))
        .await
        .expect("legacy eager dropped");
    r.handle_authenticated_message(session(partial), eager_wire(bus, 2))
        .await
        .expect("partial-caps eager dropped");
    // Unauthenticated ingress from an otherwise Wave-2 peer: no PRUNE either.
    r.handle_message(w2.peer_id, eager_wire(bus, 3))
        .await
        .expect("unauthenticated eager dropped");

    for peer in [legacy.peer_id, partial, w2.peer_id] {
        assert!(
            topic_frames_to(&r_tr, peer, bus, before).is_empty(),
            "no wire PRUNE (or anything) to a peer that cannot take it"
        );
    }
    let stats = r.wave2_stats();
    assert_eq!(stats.refused_topic_prune_sent, 0);
    assert_eq!(stats.wire_prune_sent, 0);
    assert_eq!(stats.refused_topic_dropped, 3);
    assert!(r.topics.read_topic(&bus).await.get(&bus).is_none());
}

// (f) Publish-without-subscribe custody and the ADR-013 guard.
#[tokio::test]
async fn refused_topic_serves_local_origin_iwant_without_adopting_requester() {
    let now = Instant::now();
    let (s, s_tr, r, r_tr) = wave2_pair(now).await;
    let bus = TopicId::new([0xb9; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));

    // No TopicState: IWANT is ignored outright.
    let iwant = |id: MessageIdType| {
        control_batch::encode_control_batch(vec![control_batch::HopControlOp::IWant {
            topic: bus,
            msg_ids: vec![id],
        }])
        .expect("iwant")
    };
    r.handle_authenticated_message(session(s.peer_id), iwant([0x55; 32]))
        .await
        .expect("iwant");
    assert!(r.topics.read_topic(&bus).await.get(&bus).is_none());

    // Existing state with a local-origin message (publish-without-subscribe).
    let local_id = {
        let mut guard = r.topics.write_topic(&bus).await;
        let state = guard.entry(bus).or_insert_with(|| r.new_topic_state());
        let payload = Bytes::from_static(b"leaf-publish");
        let mut header = MessageHeader::new(bus, MessageKind::Eager, 10);
        header.seal_payload_hash(Some(&payload));
        let id = header.msg_id;
        state.cache_message(id, payload, header, true);
        id
    };
    let before = r_tr.sent_frames().len();
    r.handle_authenticated_message(session(s.peer_id), iwant(local_id))
        .await
        .expect("iwant served");
    assert!(
        !topic_frames_to(&r_tr, s.peer_id, bus, before).is_empty(),
        "local-origin message is still served to the requester"
    );
    {
        let guard = r.topics.read_topic(&bus).await;
        let state = guard.get(&bus).expect("topic");
        assert!(!state.lazy_peers.contains(&s.peer_id));
        assert!(!state.eager_peers.contains(&s.peer_id));
    }
    let _ = s_tr;

    // Registered ADR-013 topics are never short-circuited by the filter.
    r.set_refused_topic_filter(Some(Arc::new(|_| true)));
    let reg_spec = crate::compat::SignedKvTopic::new(
        "fixture/refused-topic-guard",
        crate::compat::SignedKvFamily::Delta,
        1,
        [r.peer_id],
    )
    .expect("reg spec");
    let reg_topic = reg_spec.topic();
    r.legacy_migration().register(reg_spec).expect("register");
    assert!(r.is_topic_refused(&bus));
    assert!(!r.is_topic_refused(&reg_topic));
}

// (g) A peer with CAP_WIRE_PRUNE_GRAFT but not CAP_UNSIGNED_CONTROL_V1 gets
// the signed `MessageKind::Prune` fallback, and a sender honours it.
#[tokio::test]
async fn refused_topic_prune_falls_back_to_signed_for_prune_only_peer() {
    let now = Instant::now();
    let (s, s_tr) = node();
    let (r, r_tr) = node();
    grant_partial_caps(&r, &r_tr, s.peer_id, key_cache::CAP_WIRE_PRUNE_GRAFT, now);
    grant_partial_caps(&s, &s_tr, r.peer_id, key_cache::CAP_WIRE_PRUNE_GRAFT, now);
    assert!(r.peer_supports_cap(s.peer_id, key_cache::CAP_WIRE_PRUNE_GRAFT));
    assert!(!r.peer_supports_cap(s.peer_id, key_cache::CAP_UNSIGNED_CONTROL_V1));

    let bus = TopicId::new([0xba; 32]);
    let c = test_peer_id(0xc3);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));
    set_eager(&s, bus, &[r.peer_id, c]).await;

    let prune = refuse_and_capture_prune(&s, &r, &r_tr, bus).await;
    assert!(
        !control_batch::is_control_batch(inner(&prune).expect("frame")),
        "no unsigned control batch to a peer without CAP_UNSIGNED_CONTROL_V1"
    );
    assert_eq!(
        signed_kind_to(&r_tr, s.peer_id, bus, MessageKind::Prune, 0),
        1,
        "signed MessageKind::Prune fallback"
    );
    assert_eq!(r.wave2_stats().refused_topic_prune_sent, 1);
    assert_eq!(r.wave2_stats().refused_topic_dropped, 1);
    assert!(r.topics.read_topic(&bus).await.get(&bus).is_none());

    s.handle_authenticated_message(session(r.peer_id), prune)
        .await
        .expect("sender accepts signed PRUNE");
    let guard = s.topics.read_topic(&bus).await;
    let state = guard.get(&bus).expect("topic");
    assert!(!state.eager_peers.contains(&r.peer_id));
    assert!(state.lazy_peers.contains(&r.peer_id));
    assert!(state.remote_prune_suppressed_at(r.peer_id, Instant::now()));
}

// A refusing node that later subscribes recovers within one RTT: its IWANT
// clears the sender-side suppression and lazy IHAVEs resume.
#[tokio::test]
async fn refused_then_subscribed_peer_iwant_resumes_ihave() {
    let now = Instant::now();
    let (s, s_tr, r, r_tr) = wave2_pair(now).await;
    let c = test_peer_id(0xc4);
    let bus = TopicId::new([0xbb; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));
    set_eager(&s, bus, &[r.peer_id, c]).await;
    let prune = refuse_and_capture_prune(&s, &r, &r_tr, bus).await;
    s.handle_authenticated_message(session(r.peer_id), prune)
        .await
        .expect("prune");

    // While suppressed, a publish advertises nothing to r.
    let before = s_tr.sent_frames().len();
    s.publish(bus, Bytes::from_static(b"while-refused"))
        .await
        .expect("publish");
    s.drive_wave2_flush_at(Instant::now(), true, 1).await;
    assert!(topic_frames_to(&s_tr, r.peer_id, bus, before).is_empty());

    // r subscribes (stops refusing) and pulls: the IWANT clears suppression.
    r.set_refused_topic_filter(None);
    let iwant = control_batch::encode_control_batch(vec![control_batch::HopControlOp::IWant {
        topic: bus,
        msg_ids: vec![[0x44; 32]],
    }])
    .expect("iwant");
    s.handle_authenticated_message(session(r.peer_id), iwant)
        .await
        .expect("iwant");
    assert!(!s
        .topics
        .read_topic(&bus)
        .await
        .get(&bus)
        .expect("topic")
        .remote_prune_suppressed_at(r.peer_id, Instant::now()));

    let before = s_tr.sent_frames().len();
    s.publish(bus, Bytes::from_static(b"after-subscribe"))
        .await
        .expect("publish");
    s.drive_wave2_flush_at(Instant::now(), true, 2).await;
    let ops = control_ops_to(&s_tr, r.peer_id, before);
    assert!(
        ops.iter().any(
            |op| matches!(op, control_batch::HopControlOp::IHave { topic, .. } if *topic == bus)
        ),
        "lazy IHAVE to r resumes after its IWANT, got {ops:?}"
    );
}
