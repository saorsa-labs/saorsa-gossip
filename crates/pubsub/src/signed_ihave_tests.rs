//! Behaviour and deterministic measurement tests for XX-316 P0 #4 / x0x#2468
//! (reducing signed IHAVE control frames without dropping legacy wire support
//! or weakening authentication).

use super::key_cache::{Control, KeyCache, CAP_UNSIGNED_CONTROL_V1, LOCAL_WAVE2_CAPS};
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
) {
    let sess = session(peer, generation);
    local_tr.set_session(peer, generation);
    let now = Instant::now();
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
) {
    let sess = session(peer, generation);
    local_tr.set_session(peer, generation);
    let now = Instant::now();
    let mut kc = local.key_cache.lock().expect("key_cache");
    kc.observe_session(sess, now);
    let hello = kc.next_control(sess, now).expect("hello");
    kc.control_result(sess, &hello, true);
    kc.received_hello(sess);
    // Legacy <=0.5.97 peer acknowledges our pubkey for v3 key-cache Ref
    // encoding (~3,486 B) but never negotiates `Control::Capabilities`.
    kc.acknowledge(sess, &[local.signing_key.peer_id()]);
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

    // After backoff, A retries (first a Hello safety probe since caps_received
    // is false, then Capabilities { acked_peer_flags: None }), waking B to
    // re-send its confirmation echo.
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
                } => b2
                    .received_capabilities(sb, flags, acked_peer_flags)
                    .expect("b2 recv retry"),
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
                } => a2
                    .received_capabilities(sa, flags, acked_peer_flags)
                    .expect("a2 recv retry"),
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

    // Case 3: Genuine legacy <=0.5.97 peer (Hello only, ignores Capabilities)
    // sees bounded retries and then silence (no endless control spam).
    let mut modern = KeyCache::default();
    modern.observe_session(sa, now);
    let h = modern.next_control(sa, now).expect("initial hello");
    modern.control_result(sa, &h, true);
    modern.received_hello(sa);
    let c0 = modern.next_control(sa, now).expect("initial caps");
    modern.control_result(sa, &c0, true);
    let mut retries = 0usize;
    let mut t_legacy = now;
    for _ in 0..10 {
        t_legacy += Duration::from_secs(16);
        while let Some(ctrl) = modern.next_control(sa, t_legacy) {
            modern.control_result(sa, &ctrl, true);
            retries += 1;
        }
    }
    assert!(
        (1..=5).contains(&retries),
        "legacy peer must receive only bounded handshake retries, got {retries}"
    );
    assert!(modern.supports_v3(sa));
    assert!(!modern.supports_cap(sa, CAP_UNSIGNED_CONTROL_V1));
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

    negotiate_wave2_pair(&local, &local_tr, &wave2, &wave2_tr, 1, Instant::now()).await;
    setup_legacy_sg76_session(&local, &local_tr, legacy_id, 1);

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
        state.queue_retained_announce(msg_retained, &[wave2_id, legacy_id], Instant::now());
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
        state.queue_late_local_offer(wave2_id, Instant::now());
    }

    let before_stats = local.wave2_stats();
    let frames_before_flush = local_tr.sent_frames().len();
    let mut rotation = LateOfferRotation::default();
    PlumtreePubSub::flush_ihave_batches(
        &local.topics,
        &local.transport,
        &local.signing_key,
        &local.stage_stats,
        &local.outbound_budgets,
        IhaveFlushEnv {
            send_path: &local.send_path_context(),
            egress_limiter: &local.egress_limiter,
            late_rotation: &mut rotation,
        },
    )
    .await;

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
    for &p in &wave2_peers {
        setup_wave2_session(&pubsub, &transport, p, 1);
    }
    for &p in &legacy_peers {
        setup_legacy_sg76_session(&pubsub, &transport, p, 1);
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
        state.exclude_peer_from_ihave(crit_msg, legacy_peers[0], Instant::now());
        state.push_pending_ihave(crit_msg);
    }

    let mut rotation = LateOfferRotation {
        skip_normal_bulk_lazy: true,
        ..LateOfferRotation::default()
    };
    PlumtreePubSub::flush_ihave_batches(
        &pubsub.topics,
        &pubsub.transport,
        &pubsub.signing_key,
        &pubsub.stage_stats,
        &pubsub.outbound_budgets,
        IhaveFlushEnv {
            send_path: &pubsub.send_path_context(),
            egress_limiter: &pubsub.egress_limiter,
            late_rotation: &mut rotation,
        },
    )
    .await;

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
        state.push_pending_ihave(deferred_msg);
    }

    let before_deferred_count = transport.sent_frames().len();
    rotation.skip_normal_bulk_lazy = true;
    PlumtreePubSub::flush_ihave_batches(
        &pubsub.topics,
        &pubsub.transport,
        &pubsub.signing_key,
        &pubsub.stage_stats,
        &pubsub.outbound_budgets,
        IhaveFlushEnv {
            send_path: &pubsub.send_path_context(),
            egress_limiter: &pubsub.egress_limiter,
            late_rotation: &mut rotation,
        },
    )
    .await;
    assert_eq!(
        transport.sent_frames().len(),
        before_deferred_count,
        "Normal/Bulk legacy lazy peers must wait for the 300 ms coalesced tick"
    );

    // Now drive 100 Normal/Bulk messages through the 300 ms flush tick and
    // measure signed IHAVE frames & bytes vs the uncapped 300-frame baseline.
    let baseline_frames_before = transport.sent_frames().len();
    rotation.skip_normal_bulk_lazy = false;
    for i in 0u8..100 {
        let mut id = [0u8; 32];
        id[0] = i;
        id[1] = 0x55;
        {
            let mut topics = pubsub.topics.write_topic(&normal_topic).await;
            let state = topics.get_mut(&normal_topic).expect("normal topic");
            state.pending_ihave.clear();
            state.ihave_advertised.clear();
            state.push_pending_ihave(id);
        }
        PlumtreePubSub::flush_ihave_batches(
            &pubsub.topics,
            &pubsub.transport,
            &pubsub.signing_key,
            &pubsub.stage_stats,
            &pubsub.outbound_budgets,
            IhaveFlushEnv {
                send_path: &pubsub.send_path_context(),
                egress_limiter: &pubsub.egress_limiter,
                late_rotation: &mut rotation,
            },
        )
        .await;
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
