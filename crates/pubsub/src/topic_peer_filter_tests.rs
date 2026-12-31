use super::tests::{key_cache_eager, test_peer_id, test_signing_key, RecordingTransport};
use super::wave1_136_tests::negotiate_wave2_pair;
use super::*;

fn test_now() -> Instant {
    TopicState::new().last_activity
}

fn signed_control_frame(
    signer: &saorsa_gossip_identity::MlDsaKeyPair,
    topic: TopicId,
    kind: MessageKind,
    msg_id: MessageIdType,
    payload: Option<Bytes>,
) -> Bytes {
    let mut header = MessageHeader {
        version: 1,
        payload_hash: None,
        created_at_secs: None,
        topic,
        msg_id,
        kind,
        hop: 0,
        ttl: 10,
    };
    header.seal_payload_hash(payload.as_deref());
    let signature = signer
        .sign(&postcard::to_stdvec(&header).expect("header"))
        .expect("sign");
    let msg = GossipMessage {
        header,
        payload,
        signature,
        public_key: signer.public_key().to_vec(),
    };
    postcard::to_stdvec(&msg).expect("wire").into()
}

fn signed_iwant_frame(
    signer: &saorsa_gossip_identity::MlDsaKeyPair,
    topic: TopicId,
    ids: &[MessageIdType],
) -> Bytes {
    let payload: Bytes = postcard::to_stdvec(&ids.to_vec()).expect("iwant").into();
    signed_control_frame(signer, topic, MessageKind::IWant, ids[0], Some(payload))
}

fn signed_ihave_frame(
    signer: &saorsa_gossip_identity::MlDsaKeyPair,
    topic: TopicId,
    ids: &[MessageIdType],
) -> Bytes {
    let payload: Bytes = postcard::to_stdvec(&ids.to_vec()).expect("ihave").into();
    signed_control_frame(signer, topic, MessageKind::IHave, ids[0], Some(payload))
}

fn signed_ae_frame(
    signer: &saorsa_gossip_identity::MlDsaKeyPair,
    topic: TopicId,
    payload: &AntiEntropyPayload,
) -> Bytes {
    let bytes: Bytes = postcard::to_stdvec(payload).expect("ae").into();
    signed_control_frame(
        signer,
        topic,
        MessageKind::AntiEntropy,
        [0u8; 32],
        Some(bytes),
    )
}

#[tokio::test]
async fn insertion_sites_and_preferred_setters_skip_refused_peer_without_late_offer() {
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let admitted = test_peer_id(2);
    let refused = test_peer_id(3);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic_init = TopicId::new([0x11; 32]);
    let topic_set = TopicId::new([0x12; 32]);
    let topic_pref = TopicId::new([0x13; 32]);

    pubsub.set_topic_peer_filter(Some(Arc::new(move |_, peer| *peer != refused)));

    pubsub
        .publish_local(topic_init, Bytes::from_static(b"local-init"))
        .await
        .expect("publish init");
    pubsub
        .initialize_topic_peers(topic_init, vec![admitted, refused])
        .await;
    {
        let guard = pubsub.topics.read_topic(&topic_init).await;
        let state = guard.get(&topic_init).expect("topic_init");
        assert!(state.eager_peers.contains(&admitted) || state.lazy_peers.contains(&admitted));
        assert!(!state.eager_peers.contains(&refused));
        assert!(!state.lazy_peers.contains(&refused));
        assert!(state.late_local_offers.contains_key(&admitted));
        assert!(!state.late_local_offers.contains_key(&refused));
    }

    pubsub
        .publish_local(topic_set, Bytes::from_static(b"local-set"))
        .await
        .expect("publish set");
    let preferred_eager = pubsub
        .set_topic_peers_with_preferred_eager(topic_set, vec![admitted, refused], Some(refused))
        .await;
    assert!(!preferred_eager);
    {
        let guard = pubsub.topics.read_topic(&topic_set).await;
        let state = guard.get(&topic_set).expect("topic_set");
        assert!(state.eager_peers.contains(&admitted) || state.lazy_peers.contains(&admitted));
        assert!(!state.eager_peers.contains(&refused));
        assert!(!state.lazy_peers.contains(&refused));
        assert!(!state.preferred_eager_peers.contains(&refused));
        assert!(state.late_local_offers.contains_key(&admitted));
        assert!(!state.late_local_offers.contains_key(&refused));
    }

    pubsub
        .set_topic_peers(topic_pref, vec![admitted, refused])
        .await;
    let retained = pubsub
        .set_topic_preferred_eager_set(topic_pref, &[refused, admitted])
        .await;
    assert_eq!(retained, 1);
    {
        let guard = pubsub.topics.read_topic(&topic_pref).await;
        let state = guard.get(&topic_pref).expect("topic_pref");
        assert_eq!(state.preferred_eager_peers, vec![admitted]);
    }
}

#[tokio::test]
async fn iwant_for_local_origin_message_from_refused_peer_gets_no_reply_all_entries() {
    let now = test_now();
    let local_key = test_signing_key();
    let refused_key = test_signing_key();
    let admitted_key = test_signing_key();
    let local_tr = RecordingTransport::new(local_key.peer_id());
    let refused_tr = RecordingTransport::new(refused_key.peer_id());
    let admitted_tr = RecordingTransport::new(admitted_key.peer_id());

    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key,
        false,
    );
    let refused = PlumtreePubSub::new_with_task_control(
        refused_key.peer_id(),
        Arc::clone(&refused_tr),
        refused_key.clone(),
        false,
    );
    let admitted = PlumtreePubSub::new_with_task_control(
        admitted_key.peer_id(),
        Arc::clone(&admitted_tr),
        admitted_key.clone(),
        false,
    );

    negotiate_wave2_pair(&local, &local_tr, &refused, &refused_tr, 1, now).await;
    negotiate_wave2_pair(&local, &local_tr, &admitted, &admitted_tr, 1, now).await;

    let topic = TopicId::new([0x21; 32]);
    let refused_id = refused.peer_id;
    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && *p == refused_id)
    })));

    // Publish without subscribing: TopicState exists with a local-origin entry.
    local
        .publish_local(topic, Bytes::from_static(b"secret-local-origin"))
        .await
        .expect("publish");
    let msg_id = {
        let guard = local.topics.read_topic(&topic).await;
        let state = guard.get(&topic).expect("topic state");
        assert!(state.subscribers.is_empty());
        state.cached_message_ids()[0]
    };

    let refused_session = saorsa_gossip_transport::AuthenticatedSession {
        peer: refused_id,
        generation: 1,
    };
    let signed_iwant = signed_iwant_frame(&refused_key, topic, &[msg_id]);
    let batched_iwant =
        control_batch::encode_control_batch(vec![control_batch::HopControlOp::IWant {
            topic,
            msg_ids: vec![msg_id],
        }])
        .expect("batch");

    let before_refused_sends = local_tr.send_count_to(refused_id);
    local
        .handle_authenticated_message(refused_session, signed_iwant.clone())
        .await
        .expect("signed iwant drop");
    local
        .handle_authenticated_message(refused_session, batched_iwant)
        .await
        .expect("batched iwant drop");
    let served_local_origin = local
        .handle_local_origin_iwant(refused_id, signed_iwant)
        .await
        .expect("local_origin_iwant drop");
    assert!(!served_local_origin);
    local
        .handle_iwant(refused_id, topic, vec![msg_id])
        .await
        .expect("direct handle_iwant drop");

    assert_eq!(local_tr.send_count_to(refused_id), before_refused_sends);
    assert_eq!(local.wave2_stats().peer_filter_inbound_dropped, 4);
    {
        let guard = local.topics.read_topic(&topic).await;
        let state = guard.get(&topic).expect("topic state");
        assert!(!state.eager_peers.contains(&refused_id));
        assert!(!state.lazy_peers.contains(&refused_id));
    }

    // Positive control: admitted peer gets the locally originated message.
    let admitted_iwant = signed_iwant_frame(&admitted_key, topic, &[msg_id]);
    let served_admitted = local
        .handle_local_origin_iwant(admitted.peer_id, admitted_iwant)
        .await
        .expect("admitted local_origin_iwant");
    assert!(served_admitted);
    assert_eq!(
        local_tr
            .sent_frames_of_kind_to(admitted.peer_id, MessageKind::Eager)
            .len(),
        1
    );
}

#[tokio::test]
async fn eager_from_refused_peer_sends_rate_limited_prune_without_creating_topic_state() {
    let now = test_now();
    let recv_key = test_signing_key();
    let sender_key = test_signing_key();
    let unknown_author_key = test_signing_key();
    let recv_tr = RecordingTransport::new(recv_key.peer_id());
    let sender_tr = RecordingTransport::new(sender_key.peer_id());

    let recv = PlumtreePubSub::new_with_task_control(
        recv_key.peer_id(),
        Arc::clone(&recv_tr),
        recv_key,
        false,
    );
    let sender = PlumtreePubSub::new_with_task_control(
        sender_key.peer_id(),
        Arc::clone(&sender_tr),
        sender_key.clone(),
        false,
    );
    negotiate_wave2_pair(&recv, &recv_tr, &sender, &sender_tr, 1, now).await;

    let topic = TopicId::new([0x31; 32]);
    let sender_id = sender.peer_id;
    recv.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && *p == sender_id)
    })));

    let session = saorsa_gossip_transport::AuthenticatedSession {
        peer: sender_id,
        generation: 1,
    };
    let eager1 = key_cache_eager(&sender_key, topic, 1, b"refused-eager-1");
    let eager2 = key_cache_eager(&sender_key, topic, 2, b"refused-eager-2");
    let wire1: Bytes = postcard::to_stdvec(&eager1).expect("wire1").into();
    let wire2: Bytes = postcard::to_stdvec(&eager2).expect("wire2").into();

    let sends_before = recv_tr.sent_frames().len();
    recv.handle_authenticated_message(session, wire1)
        .await
        .expect("drop first eager");

    assert_eq!(recv.wave2_stats().peer_filter_inbound_dropped, 1);
    assert_eq!(recv.wave2_stats().peer_filter_prune_sent, 1);
    assert_eq!(recv.wave2_stats().wire_prune_sent, 1);
    assert!(
        !recv.topics.read_topic(&topic).await.contains_key(&topic),
        "refused EAGER must not create TopicState"
    );
    assert_eq!(
        recv.verify_by_kind_stats()
            .for_kind(MessageKind::Eager)
            .attempts,
        0
    );

    let new_frames = &recv_tr.sent_frames()[sends_before..];
    assert_eq!(new_frames.len(), 1);
    assert_eq!(new_frames[0].0, sender_id);
    let batch = control_batch::decode_control_batch(&new_frames[0].2).expect("prune batch");
    assert!(matches!(
        batch.ops.as_slice(),
        [control_batch::HopControlOp::Prune { topic: t }] if *t == topic
    ));

    // Second EAGER within the PRUNE backoff window is rate-limited.
    recv.handle_authenticated_message(session, wire2)
        .await
        .expect("drop second eager");
    assert_eq!(recv.wave2_stats().peer_filter_inbound_dropped, 2);
    assert_eq!(recv.wave2_stats().peer_filter_prune_sent, 1);
    assert_eq!(recv_tr.sent_frames().len(), sends_before + 1);
    assert!(!recv.topics.read_topic(&topic).await.contains_key(&topic));

    // v3 Ref frame from unknown author must be dropped before key-cache miss queuing.
    let unknown_eager = key_cache_eager(&unknown_author_key, topic, 3, b"v3-ref-unknown");
    let v3_ref = key_cache::encode(&unknown_eager, true).expect("encode ref");
    let misses_before = recv.key_cache_stats().cache_misses;
    let ref_in_before = recv.key_cache_stats().ref_in_frames;
    recv.handle_authenticated_message(session, v3_ref)
        .await
        .expect("drop v3 ref");
    assert_eq!(recv.key_cache_stats().cache_misses, misses_before);
    assert_eq!(recv.key_cache_stats().ref_in_frames, ref_in_before);
    assert_eq!(recv.wave2_stats().peer_filter_inbound_dropped, 3);
    assert!(!recv.topics.read_topic(&topic).await.contains_key(&topic));
}

#[tokio::test]
async fn control_and_anti_entropy_from_stranger_create_no_state_and_no_reply() {
    let now = test_now();
    let local_key = test_signing_key();
    let stranger_key = test_signing_key();
    let local_tr = RecordingTransport::new(local_key.peer_id());
    let stranger_tr = RecordingTransport::new(stranger_key.peer_id());

    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key,
        false,
    );
    let stranger = PlumtreePubSub::new_with_task_control(
        stranger_key.peer_id(),
        Arc::clone(&stranger_tr),
        stranger_key.clone(),
        false,
    );
    negotiate_wave2_pair(&local, &local_tr, &stranger, &stranger_tr, 1, now).await;

    let stranger_id = stranger.peer_id;
    let unknown_topic = TopicId::new([0x41; 32]);
    let cached_topic = TopicId::new([0x42; 32]);
    local.set_topic_peer_filter(Some(Arc::new(move |_, p| *p != stranger_id)));

    local
        .publish_local(cached_topic, Bytes::from_static(b"cached-secret"))
        .await
        .expect("publish cached");
    let cached_id = local
        .topics
        .read_topic(&cached_topic)
        .await
        .get(&cached_topic)
        .expect("cached")
        .cached_message_ids()[0];

    let session = saorsa_gossip_transport::AuthenticatedSession {
        peer: stranger_id,
        generation: 1,
    };
    let sends_before = local_tr.send_count_to(stranger_id);

    for topic in [unknown_topic, cached_topic] {
        let frames = vec![
            signed_ihave_frame(&stranger_key, topic, &[[0xaa; 32]]),
            signed_ae_frame(
                &stranger_key,
                topic,
                &AntiEntropyPayload::Digest {
                    msg_ids: vec![[0xbb; 32]],
                },
            ),
            signed_ae_frame(
                &stranger_key,
                topic,
                &AntiEntropyPayload::Response {
                    missing_ids: vec![[0xcc; 32]],
                },
            ),
            signed_control_frame(
                &stranger_key,
                topic,
                MessageKind::Graft,
                cached_id,
                Some(postcard::to_stdvec(&Some(cached_id)).expect("graft").into()),
            ),
            signed_control_frame(&stranger_key, topic, MessageKind::Prune, [0u8; 32], None),
            signed_control_frame(
                &stranger_key,
                topic,
                MessageKind::IDontWant,
                cached_id,
                Some(postcard::to_stdvec(&vec![cached_id]).expect("idw").into()),
            ),
            control_batch::encode_control_batch(vec![
                control_batch::HopControlOp::IHave {
                    topic,
                    msg_ids: vec![[0xdd; 32]],
                },
                control_batch::HopControlOp::Graft {
                    topic,
                    msg_id: Some(cached_id),
                },
                control_batch::HopControlOp::Prune { topic },
                control_batch::HopControlOp::IDontWant {
                    topic,
                    msg_ids: vec![cached_id],
                },
                control_batch::HopControlOp::AntiEntropyDigest {
                    topic,
                    msg_ids: vec![[0xee; 32]],
                },
                control_batch::HopControlOp::AntiEntropyResponse {
                    topic,
                    missing_ids: vec![[0xff; 32]],
                },
            ])
            .expect("batch"),
        ];
        for frame in frames {
            local
                .handle_authenticated_message(session, frame)
                .await
                .expect("stranger dropped");
        }
    }

    assert_eq!(local_tr.send_count_to(stranger_id), sends_before);
    assert!(
        !local
            .topics
            .read_topic(&unknown_topic)
            .await
            .contains_key(&unknown_topic),
        "unknown topic must not gain TopicState"
    );
    assert_eq!(local.wave2_stats().peer_filter_inbound_dropped, 24);
    assert_eq!(local.wave2_stats().wire_graft_received, 0);
    assert_eq!(local.wave2_stats().wire_prune_received, 0);
    assert_eq!(local.wave2_stats().idontwant_received, 0);
}

#[tokio::test]
async fn mixed_inbound_and_outbound_batches_drop_only_refused_op_without_inflating_stats() {
    let now = test_now();
    let local_key = test_signing_key();
    let peer_key = test_signing_key();
    let legacy_key = test_signing_key();
    let local_tr = RecordingTransport::new(local_key.peer_id());
    let peer_tr = RecordingTransport::new(peer_key.peer_id());

    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key,
        false,
    );
    let peer = PlumtreePubSub::new_with_task_control(
        peer_key.peer_id(),
        Arc::clone(&peer_tr),
        peer_key,
        false,
    );
    let legacy_peer = legacy_key.peer_id();
    negotiate_wave2_pair(&local, &local_tr, &peer, &peer_tr, 1, now).await;

    let topic_allowed = TopicId::new([0x51; 32]);
    let topic_refused = TopicId::new([0x52; 32]);
    let peer_id = peer.peer_id;

    // Inbound mixed batch: allowed op runs, refused op drops.
    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic_refused && *p == peer_id)
    })));
    let session = saorsa_gossip_transport::AuthenticatedSession {
        peer: peer_id,
        generation: 1,
    };
    let inbound_mixed = control_batch::encode_control_batch(vec![
        control_batch::HopControlOp::IHave {
            topic: topic_allowed,
            msg_ids: vec![[0x11; 32]],
        },
        control_batch::HopControlOp::IHave {
            topic: topic_refused,
            msg_ids: vec![[0x22; 32]],
        },
    ])
    .expect("inbound mixed");
    local
        .handle_authenticated_message(session, inbound_mixed)
        .await
        .expect("mixed inbound");
    assert!(local
        .topics
        .read_topic(&topic_allowed)
        .await
        .contains_key(&topic_allowed));
    assert!(!local
        .topics
        .read_topic(&topic_refused)
        .await
        .contains_key(&topic_refused));
    assert_eq!(local.wave2_stats().peer_filter_inbound_dropped, 1);

    // Outbound Wave-2 mixed batch: primary_topic allowed, second topic refused.
    local.set_topic_peer_filter(None);
    local
        .publish_local(topic_allowed, Bytes::from_static(b"a"))
        .await
        .expect("pub a");
    local
        .publish_local(topic_refused, Bytes::from_static(b"r"))
        .await
        .expect("pub r");
    {
        let mut g = local.topics.write_topic(&topic_allowed).await;
        g.get_mut(&topic_allowed)
            .expect("a")
            .lazy_peers
            .insert(peer_id);
    }
    {
        let mut g = local.topics.write_topic(&topic_refused).await;
        let state = g.get_mut(&topic_refused).expect("r");
        state.lazy_peers.insert(peer_id);
        state.lazy_peers.insert(legacy_peer);
    }

    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic_refused && *p == peer_id)
    })));
    let ops_before = local.wave2_stats().unsigned_control_ops_sent;
    let frames_before = local_tr.sent_frames().len();
    local.drive_wave2_flush_at(now, true, 1).await;

    let sent_wave2 = &local_tr.sent_frames()[frames_before..];
    assert_eq!(sent_wave2.len(), 1);
    assert_eq!(sent_wave2[0].0, peer_id);
    let decoded = control_batch::decode_control_batch(&sent_wave2[0].2).expect("decode");
    assert_eq!(decoded.ops.len(), 1);
    assert_eq!(decoded.ops[0].topic(), topic_allowed);
    assert_eq!(
        local.wave2_stats().unsigned_control_ops_sent,
        ops_before + 1
    );
    assert_eq!(local.wave2_stats().peer_filter_outbound_blocked, 1);

    let refused_topic_key = topic_refused.to_string();
    let refused_ihave_before = local
        .stage_stats()
        .outbound_by_topic
        .get(&refused_topic_key)
        .map_or(0, |m| m.ihave.msgs);
    assert_eq!(refused_ihave_before, 0);

    // Legacy flush with mixed targets (legacy_peer admitted, peer_id refused on topic_refused):
    // make a second legacy refused peer to exercise flush_ihave_batches filtering before metering.
    let legacy_refused = test_peer_id(99);
    {
        let mut g = local.topics.write_topic(&topic_refused).await;
        g.get_mut(&topic_refused)
            .expect("r")
            .lazy_peers
            .insert(legacy_refused);
    }
    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic_refused && (*p == peer_id || *p == legacy_refused))
    })));
    let send_path = local.send_path_context();
    let mut late_rotation = LateOfferRotation::default();
    let blocked_before = local.wave2_stats().peer_filter_outbound_blocked;
    PlumtreePubSub::flush_ihave_batches(
        &local.topics,
        &local.transport,
        &local.signing_key,
        &local.stage_stats,
        &local.outbound_budgets,
        IhaveFlushEnv {
            send_path: &send_path,
            egress_limiter: &local.egress_limiter,
            late_rotation: &mut late_rotation,
        },
    )
    .await;
    assert_eq!(
        local_tr
            .sent_frames_of_kind_to(legacy_peer, MessageKind::IHave)
            .len(),
        1
    );
    assert_eq!(local_tr.send_count_to(legacy_refused), 0);
    assert_eq!(
        local.wave2_stats().peer_filter_outbound_blocked,
        blocked_before + 1
    );
    let refused_ihave_after = local
        .stage_stats()
        .outbound_by_topic
        .get(&refused_topic_key)
        .map_or(0, |m| m.ihave.msgs);
    assert_eq!(
        refused_ihave_after, 1,
        "legacy flush must meter only admitted targets"
    );
}

#[tokio::test]
async fn publish_local_with_target_to_refused_peer_sends_nothing() {
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let admitted = test_peer_id(2);
    let refused = test_peer_id(3);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic = TopicId::new([0x61; 32]);
    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| !(*t == topic && *p == refused))));

    let res_refused = pubsub
        .publish_local_with_target(
            topic,
            Bytes::from_static(b"targeted-secret"),
            refused,
            Duration::from_secs(1),
        )
        .await
        .expect("targeted publish");
    assert_eq!(res_refused.target, TargetedPublishOutcome::Failed);
    assert_eq!(transport.send_count_to(refused), 0);
    assert_eq!(pubsub.wave2_stats().peer_filter_outbound_blocked, 1);

    let res_admitted = pubsub
        .publish_local_with_target(
            topic,
            Bytes::from_static(b"targeted-allowed"),
            admitted,
            Duration::from_secs(1),
        )
        .await
        .expect("targeted publish admitted");
    assert_eq!(res_admitted.target, TargetedPublishOutcome::Sent);
    assert_eq!(transport.send_count_to(admitted), 1);
}

#[tokio::test]
async fn reapply_evicts_every_queue_keeps_last_wire_prune_sent_and_runs_degree_maintenance() {
    let now = test_now();
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic = TopicId::new([0x71; 32]);
    let admitted_eager = test_peer_id(2);
    let admitted_lazy = test_peer_id(3);
    let admitted_fallback = test_peer_id(4);
    let refused = test_peer_id(5);
    let refused_2 = test_peer_id(6);
    let newly_admitted = test_peer_id(7);

    let msg_a = [0xa1; 32];
    let msg_b = [0xa2; 32];
    let msg_c = [0xa3; 32];

    {
        let mut guard = pubsub.topics.write_topic(&topic).await;
        let state = guard
            .entry(topic)
            .or_insert_with(|| pubsub.new_topic_state());

        // 1. eager_peers & 2. lazy_peers (make eager full at ceiling so admitted_lazy stays lazy until eviction).
        state.eager_peers.insert(admitted_eager);
        state.eager_peers.insert(refused);
        state.lazy_peers.insert(admitted_lazy);
        state.lazy_peers.insert(refused_2);
        state.legacy_ihave_owed.insert(refused_2);
        state.legacy_ihave_owed.insert(admitted_lazy);

        // 3. preferred_eager_peers (exceeds default ceiling only if we set configured_max_eager_degree small).
        state.configured_max_eager_degree = 1;
        state.preferred_eager_peers = vec![admitted_eager, refused];
        state.refresh_preferred_eager_ceiling();
        assert_eq!(state.max_eager_degree, 2);

        // 4. late_local_offers
        state.late_local_offers.insert(
            refused,
            LateLocalOffer {
                cutoff: now,
                cursor: None,
                failures: 0,
                next_attempt: None,
            },
        );
        state.late_local_offers.insert(
            admitted_eager,
            LateLocalOffer {
                cutoff: now,
                cursor: None,
                failures: 0,
                next_attempt: None,
            },
        );

        // 5. outstanding_iwants
        state.outstanding_iwants.insert(
            msg_a,
            OutstandingIwant {
                peer: refused,
                requested_at: now,
                retry_pending: false,
                failures: 0,
                retry_not_before: None,
            },
        );
        state.outstanding_iwants.insert(
            msg_b,
            OutstandingIwant {
                peer: admitted_eager,
                requested_at: now,
                retry_pending: false,
                failures: 0,
                retry_not_before: None,
            },
        );

        // 6. deferred_iwants
        state.deferred_iwants.push(DeferredIwant {
            peer: refused,
            msg_ids: vec![msg_a],
            requested_at: now,
        });
        state.deferred_iwants.push(DeferredIwant {
            peer: admitted_eager,
            msg_ids: vec![msg_b],
            requested_at: now,
        });

        // 7. deferred_eager_replies
        state
            .deferred_eager_replies
            .push(DeferredEagerReply::new(refused, msg_a, now));
        state
            .deferred_eager_replies
            .push(DeferredEagerReply::new(admitted_eager, msg_b, now));

        // 8. eager_reply_claims
        state.insert_eager_reply_claim(refused, msg_a, now);
        state.insert_eager_reply_claim(admitted_eager, msg_b, now);

        // 9. stranded_ihave[].targets
        state.queue_stranded_ihave(msg_a, &[refused, admitted_eager]);

        // 10. lazy_withheld[].targets
        state.queue_lazy_withheld(msg_a, &[refused, admitted_eager], false);
        state.queue_lazy_withheld(msg_b, &[refused], false);

        // 11. pending_graft_timers:
        // msg_a: current = refused, fallbacks = [refused_2, admitted_fallback] -> promote admitted_fallback
        state.pending_graft_timers.insert(
            msg_a,
            PendingGraftTimer {
                deadline: now + Duration::from_millis(200),
                current_peer: refused,
                current_delay: Duration::from_millis(200),
                fallback_peers: VecDeque::from([
                    (refused_2, Duration::from_millis(250)),
                    (admitted_fallback, Duration::from_millis(300)),
                ]),
                attempted_primary: false,
                retry_count: 0,
                reply_window: None,
            },
        );
        // msg_b: current = refused, no admitted fallbacks -> drop timer
        state.pending_graft_timers.insert(
            msg_b,
            PendingGraftTimer {
                deadline: now + Duration::from_millis(200),
                current_peer: refused,
                current_delay: Duration::from_millis(200),
                fallback_peers: VecDeque::from([(refused_2, Duration::from_millis(250))]),
                attempted_primary: false,
                retry_count: 0,
                reply_window: None,
            },
        );
        // msg_c: current = admitted_eager, fallbacks = [refused, admitted_fallback] -> strip refused
        state.pending_graft_timers.insert(
            msg_c,
            PendingGraftTimer {
                deadline: now + Duration::from_millis(200),
                current_peer: admitted_eager,
                current_delay: Duration::from_millis(200),
                fallback_peers: VecDeque::from([
                    (refused, Duration::from_millis(250)),
                    (admitted_fallback, Duration::from_millis(300)),
                ]),
                attempted_primary: false,
                retry_count: 0,
                reply_window: None,
            },
        );
        pubsub
            .wave2_graft_timers_pending
            .store(3, Ordering::Release);

        // 12. last_wire_prune_sent must be preserved across eviction.
        state.last_wire_prune_sent.insert(refused, now);

        // Adjust configured_max_eager_degree to 2 so degree maintenance promotes admitted_lazy
        // once refused leaves eager_peers.
        state.configured_max_eager_degree = 2;
        state.refresh_preferred_eager_ceiling();
    }

    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && (*p == refused || *p == refused_2))
    })));
    let evicted = pubsub.reapply_topic_peer_filter(topic).await;
    assert_eq!(evicted, 2);
    assert_eq!(pubsub.wave2_stats().peer_filter_evicted, 2);

    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let state = guard.get(&topic).expect("topic state");

        assert!(!state.eager_peers.contains(&refused));
        assert!(state.eager_peers.contains(&admitted_eager));
        // Degree maintenance promoted admitted_lazy into eager_peers.
        assert!(state.eager_peers.contains(&admitted_lazy));
        assert!(!state.lazy_peers.contains(&refused_2));
        assert!(!state.legacy_ihave_owed.contains(&refused_2));

        assert_eq!(state.preferred_eager_peers, vec![admitted_eager]);
        assert_eq!(state.max_eager_degree, 2);

        assert!(!state.late_local_offers.contains_key(&refused));
        assert!(state.late_local_offers.contains_key(&admitted_eager));

        assert!(!state.outstanding_iwants.contains_key(&msg_a));
        assert!(state.outstanding_iwants.contains_key(&msg_b));

        assert_eq!(state.deferred_iwants.len(), 1);
        assert_eq!(state.deferred_iwants[0].peer, admitted_eager);

        assert_eq!(state.deferred_eager_replies.len(), 1);
        assert_eq!(state.deferred_eager_replies[0].peer, admitted_eager);

        assert!(!state.eager_reply_claims.contains_key(&(refused, msg_a)));
        assert!(state
            .eager_reply_claims
            .contains_key(&(admitted_eager, msg_b)));

        assert_eq!(state.stranded_ihave[0].targets, vec![admitted_eager]);

        assert_eq!(state.lazy_withheld.len(), 1);
        assert_eq!(state.lazy_withheld[0].msg_id, msg_a);
        assert_eq!(state.lazy_withheld[0].targets, vec![admitted_eager]);

        let timer_a = state
            .pending_graft_timers
            .get(&msg_a)
            .expect("msg_a promoted");
        assert_eq!(timer_a.current_peer, admitted_fallback);
        assert!(timer_a.fallback_peers.is_empty());
        assert!(
            !state.pending_graft_timers.contains_key(&msg_b),
            "msg_b timer with no admitted fallback must drop"
        );
        let timer_c = state.pending_graft_timers.get(&msg_c).expect("msg_c kept");
        assert_eq!(timer_c.current_peer, admitted_eager);
        assert_eq!(timer_c.fallback_peers.len(), 1);
        assert_eq!(timer_c.fallback_peers[0].0, admitted_fallback);
        assert_eq!(pubsub.wave2_graft_timers_pending.load(Ordering::Acquire), 2);

        // last_wire_prune_sent retained.
        assert!(state.last_wire_prune_sent.contains_key(&refused));
        // Eviction-only: newly_admitted was not inserted.
        assert!(!state.eager_peers.contains(&newly_admitted));
        assert!(!state.lazy_peers.contains(&newly_admitted));
    }
}

#[tokio::test]
async fn filter_change_between_planning_and_sending_drops_wave2_batch_before_metering() {
    let now = test_now();
    let local_key = test_signing_key();
    let peer_key = test_signing_key();
    let local_tr = RecordingTransport::new(local_key.peer_id());
    let peer_tr = RecordingTransport::new(peer_key.peer_id());

    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key,
        false,
    );
    let peer = PlumtreePubSub::new_with_task_control(
        peer_key.peer_id(),
        Arc::clone(&peer_tr),
        peer_key,
        false,
    );
    negotiate_wave2_pair(&local, &local_tr, &peer, &peer_tr, 1, now).await;

    let topic_1 = TopicId::new([0x81; 32]);
    let topic_2 = TopicId::new([0x82; 32]);
    let peer_id = peer.peer_id;
    let refused_slot: Arc<StdRwLock<Option<TopicId>>> = Arc::new(StdRwLock::new(None));
    let refused_ref = Arc::clone(&refused_slot);
    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        if *p == peer_id {
            refused_ref.read().ok().and_then(|g| *g) != Some(*t)
        } else {
            true
        }
    })));

    local
        .publish_local(topic_1, Bytes::from_static(b"allowed"))
        .await
        .expect("pub 1");
    local
        .publish_local(topic_2, Bytes::from_static(b"restricted"))
        .await
        .expect("pub 2");
    for topic in [topic_1, topic_2] {
        let mut g = local.topics.write_topic(&topic).await;
        g.get_mut(&topic).expect("state").lazy_peers.insert(peer_id);
    }

    let send_path = local.send_path_context();
    let mut in_flight_normal_peers = HashMap::new();
    let mut in_flight_normal_tasks = HashMap::new();
    let work = PlumtreePubSub::prepare_wave2_flush_work(
        &local.topics,
        &local.transport,
        &local.key_cache,
        &local.stage_stats,
        &send_path,
        &local.confirmed_wave2_sessions,
        &local.wave2_graft_timers_pending,
        &local.wave2_critical_ihave_pending,
        &in_flight_normal_peers,
        WAVE2_FLUSH_MAX_CONCURRENT_SENDS + 32,
        now,
        true,
        1,
    )
    .await;
    assert_eq!(work.batch_tasks.len(), 1);
    assert_eq!(work.batch_tasks[0].weights.len(), 2);

    // Refuse the non-primary topic AFTER planning so primary_topic stays allowed.
    let primary_topic = work.batch_tasks[0].primary_topic;
    let non_primary = if primary_topic == topic_1 {
        topic_2
    } else {
        topic_1
    };
    *refused_slot.write().expect("refused slot") = Some(non_primary);

    let frames_before = local_tr.sent_frames().len();
    let w2_before = local.wave2_stats();
    let outbound_before = local.stage_stats().outbound_by_topic;

    let mut in_flight = tokio::task::JoinSet::new();
    PlumtreePubSub::spawn_wave2_work_into(
        &mut in_flight,
        &mut in_flight_normal_peers,
        &mut in_flight_normal_tasks,
        &local.wave2_critical_ihave_pending,
        &local.transport,
        &local.key_cache,
        &local.signing_key,
        &local.stage_stats,
        &local.wave2_stats,
        &local.egress_limiter,
        &send_path,
        work,
    );
    assert!(in_flight.is_empty());
    assert_eq!(local_tr.sent_frames().len(), frames_before);

    let w2_after = local.wave2_stats();
    assert_eq!(
        w2_after.peer_filter_outbound_blocked,
        w2_before.peer_filter_outbound_blocked + 1
    );
    assert_eq!(
        w2_after.unsigned_control_batches_sent,
        w2_before.unsigned_control_batches_sent
    );
    assert_eq!(
        w2_after.unsigned_control_ops_sent,
        w2_before.unsigned_control_ops_sent
    );
    assert_eq!(
        w2_after.unsigned_control_bytes_sent,
        w2_before.unsigned_control_bytes_sent
    );
    assert_eq!(
        local.stage_stats().outbound_by_topic.len(),
        outbound_before.len()
    );

    // pending_ihave stays intact for re-planning.
    assert!(!local
        .topics
        .read_topic(&topic_1)
        .await
        .get(&topic_1)
        .expect("1")
        .pending_ihave
        .is_empty());
    assert!(!local
        .topics
        .read_topic(&topic_2)
        .await
        .get(&topic_2)
        .expect("2")
        .pending_ihave
        .is_empty());
}

#[tokio::test]
async fn legacy_compat_registered_topic_is_filtered_while_key_cache_control_is_exempt() {
    let now = test_now();
    let local_key = test_signing_key();
    let peer_key = test_signing_key();
    let local_tr = RecordingTransport::new(local_key.peer_id());
    let peer_tr = RecordingTransport::new(peer_key.peer_id());

    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key.clone(),
        false,
    );
    let peer = PlumtreePubSub::new_with_task_control(
        peer_key.peer_id(),
        Arc::clone(&peer_tr),
        peer_key.clone(),
        false,
    );

    // Deny-all filter must NOT break hop-local key-cache control negotiation.
    local.set_topic_peer_filter(Some(Arc::new(|_, _| false)));
    peer.set_topic_peer_filter(Some(Arc::new(|_, _| false)));
    negotiate_wave2_pair(&local, &local_tr, &peer, &peer_tr, 1, now).await;
    assert!(local.peer_supports_cap(peer.peer_id, key_cache::CAP_WIRE_PRUNE_GRAFT));

    let reg_spec = crate::compat::SignedKvTopic::new(
        "fixture/2872-reg",
        crate::compat::SignedKvFamily::Delta,
        1,
        [local_key.peer_id(), peer_key.peer_id()],
    )
    .expect("reg spec");
    let reg_topic = reg_spec.topic();
    local
        .legacy_migration()
        .register(reg_spec)
        .expect("register");

    let session = saorsa_gossip_transport::AuthenticatedSession {
        peer: peer.peer_id,
        generation: 1,
    };
    let sends_before = local_tr.send_count_to(peer.peer_id);

    // Inbound EAGER on registered topic from refused peer: dropped, NO PRUNE, no TopicState.
    let eager = key_cache_eager(&peer_key, reg_topic, 1, b"reg-eager");
    let eager_wire: Bytes = postcard::to_stdvec(&eager).expect("wire").into();
    local
        .handle_authenticated_message(session, eager_wire)
        .await
        .expect("drop reg eager");
    assert_eq!(local.wave2_stats().peer_filter_inbound_dropped, 1);
    assert_eq!(local.wave2_stats().peer_filter_prune_sent, 0);
    assert_eq!(local_tr.send_count_to(peer.peer_id), sends_before);
    assert!(!local
        .topics
        .read_topic(&reg_topic)
        .await
        .contains_key(&reg_topic));

    // Inbound IWANT on registered topic from refused peer: dropped, no reply.
    let iwant_wire = signed_iwant_frame(&peer_key, reg_topic, &[[0x77; 32]]);
    local
        .handle_authenticated_message(session, iwant_wire)
        .await
        .expect("drop reg iwant");
    assert_eq!(local.wave2_stats().peer_filter_inbound_dropped, 2);
    assert_eq!(local_tr.send_count_to(peer.peer_id), sends_before);

    // Outbound send on registered topic to refused peer: blocked with Filtered.
    let outcome = local
        .send_to_peer_bounded_outcome(
            reg_topic,
            peer.peer_id,
            GossipStreamType::PubSub,
            Bytes::from_static(b"out"),
            "EAGER",
            false,
        )
        .await
        .expect("filtered outcome");
    assert_eq!(outcome, PeerSendOutcome::Filtered);
    assert_eq!(local_tr.send_count_to(peer.peer_id), sends_before);
    assert_eq!(local.wave2_stats().peer_filter_outbound_blocked, 1);
}

#[tokio::test]
async fn blocked_send_returns_filtered_and_does_not_poison_peer_cooling() {
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let refused = test_peer_id(8);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic = TopicId::new([0x91; 32]);
    pubsub.set_topic_peers(topic, vec![refused]).await;
    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| !(*t == topic && *p == refused))));

    // Direct choke point returns Filtered, never TimedOut.
    let direct = PlumtreePubSub::send_to_peer_with_timeout(
        Arc::clone(&pubsub.transport),
        Arc::clone(&pubsub.egress_limiter),
        Arc::clone(&pubsub.stage_stats),
        Arc::clone(&pubsub.peer_rtt_tracker),
        Arc::clone(&pubsub.wave2_stats),
        Arc::clone(&pubsub.topic_peer_filter),
        PeerSendRequest {
            reservation: None,
            topic,
            peer: refused,
            stream_type: GossipStreamType::PubSub,
            bytes: Bytes::from_static(b"blocked"),
            op: "EAGER",
            send_timeout: None,
        },
    )
    .await
    .expect("choke point");
    assert_eq!(direct, PeerSendOutcome::Filtered);

    // Repeated blocked sends must not poison peer_cooling or timeout counters.
    for _ in 0..(PEER_TIMEOUT_THRESHOLD + 2) {
        let outcome = pubsub
            .send_to_peer_bounded_outcome(
                topic,
                refused,
                GossipStreamType::PubSub,
                Bytes::from_static(b"blocked-bounded"),
                "EAGER",
                false,
            )
            .await
            .expect("bounded outcome");
        assert_eq!(outcome, PeerSendOutcome::Filtered);

        let (_, counts, _) = pubsub
            .parallel_send_to_peers(
                topic,
                vec![refused],
                GossipStreamType::PubSub,
                Bytes::from_static(b"blocked-fanout"),
                "EAGER",
                false,
            )
            .await;
        assert_eq!(counts.attempted, 0);
        assert_eq!(counts.succeeded, 0);
    }

    assert_eq!(transport.send_count_to(refused), 0);
    assert_eq!(pubsub.stage_stats().republish_per_peer_timeout, 0);
    assert!(pubsub.stage_stats().suppressed_peers.is_empty());
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let state = guard.get(&topic).expect("topic state");
        assert!(!state.peer_cooling.contains_key(&refused));
    }
}

#[tokio::test]
async fn anti_entropy_picks_only_admitted_peers() {
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let admitted = test_peer_id(2);
    let refused_1 = test_peer_id(3);
    let refused_2 = test_peer_id(4);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic = TopicId::new([0xa1; 32]);
    pubsub
        .publish_local(topic, Bytes::from_static(b"ae-msg"))
        .await
        .expect("publish");
    {
        let mut guard = pubsub.topics.write_topic(&topic).await;
        let state = guard.get_mut(&topic).expect("topic");
        state.eager_peers.insert(refused_1);
        state.lazy_peers.insert(refused_2);
        state.lazy_peers.insert(admitted);
    }

    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && (*p == refused_1 || *p == refused_2))
    })));

    let send_path = pubsub.send_path_context();
    PlumtreePubSub::run_periodic_anti_entropy_tick(
        &pubsub.topics,
        &pubsub.transport,
        &pubsub.signing_key,
        &pubsub.stage_stats,
        &pubsub.outbound_budgets,
        &pubsub.egress_limiter,
        &send_path,
    )
    .await;

    assert_eq!(transport.send_count_to(refused_1), 0);
    assert_eq!(transport.send_count_to(refused_2), 0);
    assert_eq!(
        transport
            .sent_frames_of_kind_to(admitted, MessageKind::AntiEntropy)
            .len(),
        1
    );

    pubsub
        .trigger_anti_entropy(topic)
        .await
        .expect("trigger_anti_entropy");
    assert_eq!(transport.send_count_to(refused_1), 0);
    assert_eq!(transport.send_count_to(refused_2), 0);
    assert_eq!(
        transport
            .sent_frames_of_kind_to(admitted, MessageKind::AntiEntropy)
            .len(),
        2
    );

    // When only refused peers exist, anti-entropy sends nothing.
    pubsub.set_topic_peer_filter(Some(Arc::new(|_, _| false)));
    let admitted_before = transport.send_count_to(admitted);
    PlumtreePubSub::run_periodic_anti_entropy_tick(
        &pubsub.topics,
        &pubsub.transport,
        &pubsub.signing_key,
        &pubsub.stage_stats,
        &pubsub.outbound_budgets,
        &pubsub.egress_limiter,
        &send_path,
    )
    .await;
    pubsub
        .trigger_anti_entropy(topic)
        .await
        .expect("trigger_anti_entropy all refused");
    assert_eq!(transport.send_count_to(admitted), admitted_before);
    assert_eq!(transport.send_count_to(refused_1), 0);
    assert_eq!(transport.send_count_to(refused_2), 0);
}
