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

fn inner(frame: &Bytes) -> Option<&[u8]> {
    key_cache::strip_priority_hint(frame)
        .ok()
        .map(|(_, rest)| rest)
}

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

    let s_before = s_tr.sent_frames().len();
    s.publish(bus, Bytes::from_static(b"after-prune"))
        .await
        .expect("publish");
    assert!(
        topic_frames_to(&s_tr, r.peer_id, bus, s_before).is_empty(),
        "sender must stop EAGER forwarding of the refused topic"
    );
    assert!(!topic_frames_to(&s_tr, c, bus, s_before).is_empty());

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

    let later = Instant::now() + DUPLICATE_PRUNE_BACKOFF + Duration::from_secs(1);
    r.prune_refused_topic_sender_at(bus, s.peer_id, later).await;
    assert_eq!(r.wave2_stats().refused_topic_prune_sent, 2);
    r.prune_refused_topic_sender_at(bus, s.peer_id, later).await;
    assert_eq!(r.wave2_stats().refused_topic_prune_sent, 2);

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

#[tokio::test]
async fn refused_topic_serves_local_origin_iwant_without_adopting_requester() {
    let now = Instant::now();
    let (s, s_tr, r, r_tr) = wave2_pair(now).await;
    let bus = TopicId::new([0xb9; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));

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

    let before = s_tr.sent_frames().len();
    s.publish(bus, Bytes::from_static(b"while-refused"))
        .await
        .expect("publish");
    s.drive_wave2_flush_at(Instant::now(), true, 1).await;
    assert!(topic_frames_to(&s_tr, r.peer_id, bus, before).is_empty());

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

fn signed_ihave_ids_to(
    tr: &RecordingTransport,
    peer: PeerId,
    topic: TopicId,
    since: usize,
) -> Vec<Vec<MessageIdType>> {
    tr.sent_frames()[since..]
        .iter()
        .filter(|(to, _, _)| *to == peer)
        .filter_map(|(_, _, frame)| {
            let bytes = inner(frame)?;
            if control_batch::is_control_batch(bytes) {
                return None;
            }
            let msg = if key_cache::is_v3(bytes) {
                match key_cache::decode(bytes).ok()? {
                    key_cache::Decoded::Full(msg, _) | key_cache::Decoded::Ref(msg, _) => msg,
                }
            } else {
                postcard::from_bytes::<GossipMessage>(bytes).ok()?
            };
            (msg.header.topic == topic && msg.header.kind == MessageKind::IHave)
                .then(|| postcard::from_bytes(msg.payload.as_ref()?).ok())
                .flatten()
        })
        .collect()
}

async fn cache_local_origin(node: &Node, topic: TopicId, body: &'static [u8]) -> MessageIdType {
    let mut guard = node.topics.write_topic(&topic).await;
    let state = guard.entry(topic).or_insert_with(|| node.new_topic_state());
    let payload = Bytes::from_static(body);
    let mut header = MessageHeader::new(topic, MessageKind::Eager, 10);
    header.seal_payload_hash(Some(&payload));
    let id = header.msg_id;
    state.cache_message(id, payload, header, true);
    id
}

#[tokio::test]
async fn retained_v3_announce_partitions_wave2_cb_only_and_legacy_targets() {
    let now = Instant::now();
    let (host, host_tr) = node();
    let (w2, w2_tr) = node();
    let (legacy, legacy_tr) = node();
    legacy.set_wave2_capabilities_enabled(false);
    negotiate_wave2_pair(&host, &host_tr, &w2, &w2_tr, 1, now).await;
    negotiate_wave2_pair(&host, &host_tr, &legacy, &legacy_tr, 1, now).await;
    let cb_only = test_signing_key().peer_id();
    grant_partial_caps(
        &host,
        &host_tr,
        cb_only,
        key_cache::CAP_CONTENT_BOUND_MSG_ID,
        now,
    );
    assert!(host.transport.supports_unsigned_control_v1(w2.peer_id));
    assert!(host.transport.supports_content_bound_msg_id(w2.peer_id));
    assert!(host.transport.supports_content_bound_msg_id(cb_only));
    assert!(!host.transport.supports_unsigned_control_v1(cb_only));
    assert!(!host.transport.supports_content_bound_msg_id(legacy.peer_id));

    let topic = TopicId::new([0xa3; 32]);
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let (id_v3, id_v1) = {
        let mut guard = host.topics.write_topic(&topic).await;
        let state = guard.entry(topic).or_insert_with(|| host.new_topic_state());
        let p3 = Bytes::from_static(b"retained-v3");
        let mut h3 = MessageHeader::new(topic, MessageKind::Eager, 10);
        h3.seal_content_bound_v3(Some(&p3), created_at);
        let id3 = h3.msg_id;
        state.cache_message(id3, p3, h3, true);
        let p1 = Bytes::from_static(b"retained-v1");
        let mut h1 = MessageHeader::new(topic, MessageKind::Eager, 10);
        h1.seal_payload_hash(Some(&p1));
        let id1 = h1.msg_id;
        state.cache_message(id1, p1, h1, true);
        for id in [id3, id1] {
            state.queue_lazy_withheld(id, &[w2.peer_id, cb_only, legacy.peer_id], false);
            state
                .lazy_withheld
                .iter_mut()
                .find(|entry| entry.msg_id == id)
                .expect("entry")
                .retain_until = Some(now + Duration::from_secs(10));
        }
        (id3, id1)
    };

    let before = host_tr.sent_frames().len();
    let mut rotation = LateOfferRotation::default();
    flush_signed_ihaves(&host, &mut rotation).await;

    let both: HashSet<MessageIdType> = [id_v3, id_v1].into_iter().collect();
    let w2_ids: HashSet<MessageIdType> = control_ops_to(&host_tr, w2.peer_id, before)
        .into_iter()
        .filter_map(|op| match op {
            control_batch::HopControlOp::IHave { topic: t, msg_ids } if t == topic => Some(msg_ids),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(w2_ids, both);
    assert!(signed_ihave_ids_to(&host_tr, w2.peer_id, topic, before).is_empty());

    let cb_ids: HashSet<MessageIdType> = signed_ihave_ids_to(&host_tr, cb_only, topic, before)
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(cb_ids, both);
    assert!(control_ops_to(&host_tr, cb_only, before).is_empty());

    assert_eq!(
        signed_ihave_ids_to(&host_tr, legacy.peer_id, topic, before),
        vec![vec![id_v1]]
    );
    assert!(control_ops_to(&host_tr, legacy.peer_id, before).is_empty());

    assert!(host
        .topics
        .read_topic(&topic)
        .await
        .get(&topic)
        .expect("topic")
        .retained_announce_work()
        .is_none());
}

#[tokio::test]
async fn refused_topic_dropped_counts_every_refused_control_kind_only() {
    let now = Instant::now();
    let (s, _s_tr, r, r_tr) = wave2_pair(now).await;
    let bus = TopicId::new([0xbc; 32]);
    let inbox = TopicId::new([0x1d; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));
    let ids = vec![[0x46; 32]];
    let verifies_before = r.verify_by_kind_stats();

    let unsigned_ops = vec![
        control_batch::HopControlOp::IHave {
            topic: bus,
            msg_ids: ids.clone(),
        },
        control_batch::HopControlOp::IWant {
            topic: bus,
            msg_ids: ids.clone(),
        },
        control_batch::HopControlOp::Prune { topic: bus },
        control_batch::HopControlOp::Graft {
            topic: bus,
            msg_id: None,
        },
        control_batch::HopControlOp::IDontWant {
            topic: bus,
            msg_ids: ids.clone(),
        },
        control_batch::HopControlOp::AntiEntropyDigest {
            topic: bus,
            msg_ids: ids.clone(),
        },
        control_batch::HopControlOp::AntiEntropyResponse {
            topic: bus,
            missing_ids: ids.clone(),
        },
    ];
    let unsigned_count = unsigned_ops.len() as u64;
    r.handle_authenticated_message(
        session(s.peer_id),
        control_batch::encode_control_batch(unsigned_ops).expect("encode"),
    )
    .await
    .expect("refused unsigned ops are ignored");
    assert_eq!(r.wave2_stats().refused_topic_dropped, unsigned_count);

    let signed_kinds = [
        MessageKind::IHave,
        MessageKind::IWant,
        MessageKind::Prune,
        MessageKind::Graft,
        MessageKind::IDontWant,
        MessageKind::AntiEntropy,
    ];
    for kind in signed_kinds {
        let frame = signed_frame(&s, bus, kind, postcard::to_stdvec(&ids).expect("ids"));
        r.handle_authenticated_message(session(s.peer_id), frame)
            .await
            .expect("refused signed control is ignored");
    }
    assert_eq!(
        r.wave2_stats().refused_topic_dropped,
        unsigned_count + signed_kinds.len() as u64
    );
    assert_eq!(r.verify_by_kind_stats(), verifies_before);
    assert!(r.topics.read_topic(&bus).await.get(&bus).is_none());
    let dropped = r.wave2_stats().refused_topic_dropped;

    let accepted = control_batch::encode_control_batch(vec![control_batch::HopControlOp::IHave {
        topic: inbox,
        msg_ids: vec![[0x47; 32]],
    }])
    .expect("encode");
    r.handle_authenticated_message(session(s.peer_id), accepted)
        .await
        .expect("accepted IHAVE");
    assert_eq!(r.wave2_stats().refused_topic_dropped, dropped);

    let local_id = cache_local_origin(&r, bus, b"custody").await;
    let before = r_tr.sent_frames().len();
    let iwant = control_batch::encode_control_batch(vec![control_batch::HopControlOp::IWant {
        topic: bus,
        msg_ids: vec![local_id],
    }])
    .expect("iwant");
    r.handle_authenticated_message(session(s.peer_id), iwant)
        .await
        .expect("custody IWANT served");
    assert!(!topic_frames_to(&r_tr, s.peer_id, bus, before).is_empty());
    assert_eq!(r.wave2_stats().refused_topic_dropped, dropped);
}

#[tokio::test]
async fn refused_custody_iwant_for_unknown_id_does_not_touch_topic_state() {
    let now = Instant::now();
    let (s, _s_tr, r, r_tr) = wave2_pair(now).await;
    let bus = TopicId::new([0xbe; 32]);
    r.set_refused_topic_filter(Some(Arc::new(move |topic| *topic == bus)));
    cache_local_origin(&r, bus, b"custody").await;
    let stale = Instant::now()
        .checked_sub(Duration::from_secs(60))
        .expect("instant");
    {
        let mut guard = r.topics.write_topic(&bus).await;
        guard.get_mut(&bus).expect("topic").last_activity = stale;
    }

    let unknown = vec![[0x57; 32]];
    let unsigned = control_batch::encode_control_batch(vec![control_batch::HopControlOp::IWant {
        topic: bus,
        msg_ids: unknown.clone(),
    }])
    .expect("iwant");
    let signed = signed_frame(
        &s,
        bus,
        MessageKind::IWant,
        postcard::to_stdvec(&unknown).expect("ids"),
    );
    let before = r_tr.sent_frames().len();
    for frame in [unsigned, signed] {
        r.handle_authenticated_message(session(s.peer_id), frame)
            .await
            .expect("refused custody IWANT");
    }

    let guard = r.topics.read_topic(&bus).await;
    let state = guard.get(&bus).expect("custody state kept");
    assert_eq!(state.last_activity, stale);
    assert!(!state.lazy_peers.contains(&s.peer_id));
    assert!(!state.eager_peers.contains(&s.peer_id));
    assert!(topic_frames_to(&r_tr, s.peer_id, bus, before).is_empty());
}

#[tokio::test]
async fn wave2_lazy_sample_excludes_remote_pruned_peers_before_cap() {
    let (n, _tr) = node();
    let mut state = n.new_topic_state();
    let topic = TopicId::new([0xbf; 32]);
    let now = Instant::now();
    let suppressed: Vec<PeerId> = (0..45u8).map(|i| test_peer_id(0x40 + i)).collect();
    let active: Vec<PeerId> = (0..5u8).map(|i| test_peer_id(0x90 + i)).collect();
    for peer in suppressed.iter().chain(&active) {
        state.lazy_peers.insert(*peer);
    }
    for peer in &suppressed {
        state
            .remote_prune_backoff
            .insert(*peer, now + DUPLICATE_PRUNE_BACKOFF);
    }
    let remote_pruned = state.hand_off_remote_pruned_lazy_peers_at(&[[0x58; 32]], now);
    assert_eq!(remote_pruned.len(), suppressed.len());

    let active_set: HashSet<PeerId> = active.iter().copied().collect();
    for tick in 0..64u64 {
        let sampled: HashSet<PeerId> = state
            .sample_lazy_peers_for_wave2(topic, tick, WAVE2_D_LAZY_CAP, &remote_pruned)
            .into_iter()
            .collect();
        assert_eq!(sampled, active_set, "tick {tick}");
    }

    for i in 0..10u8 {
        state.lazy_peers.insert(test_peer_id(0xa0 + i));
    }
    for tick in 0..64u64 {
        let sampled =
            state.sample_lazy_peers_for_wave2(topic, tick, WAVE2_D_LAZY_CAP, &remote_pruned);
        assert_eq!(sampled.len(), WAVE2_D_LAZY_CAP);
        assert!(sampled.iter().all(|peer| !remote_pruned.contains(peer)));
    }
}
