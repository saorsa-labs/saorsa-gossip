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

        state.eager_peers.insert(admitted_eager);
        state.eager_peers.insert(refused);
        state.lazy_peers.insert(admitted_lazy);
        state.lazy_peers.insert(refused_2);
        state.legacy_ihave_owed.insert(refused_2);
        state.legacy_ihave_owed.insert(admitted_lazy);

        state.configured_max_eager_degree = 2;
        state.preferred_eager_peers = vec![admitted_eager, refused, refused_2];
        state.refresh_preferred_eager_ceiling();
        assert_eq!(state.max_eager_degree, 3);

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

        state
            .deferred_eager_replies
            .push(DeferredEagerReply::new(refused, msg_a, now));
        state
            .deferred_eager_replies
            .push(DeferredEagerReply::new(admitted_eager, msg_b, now));

        state.insert_eager_reply_claim(refused, msg_a, now);
        state.insert_eager_reply_claim(admitted_eager, msg_b, now);

        state.queue_stranded_ihave(msg_a, &[refused, admitted_eager]);

        state.queue_lazy_withheld(msg_a, &[refused, admitted_eager], false);
        state.queue_lazy_withheld(msg_b, &[refused], false);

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

        // Must be preserved across eviction so rate limiting survives reconnect/eviction.
        state.last_wire_prune_sent.insert(refused, now);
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

        assert!(state.last_wire_prune_sent.contains_key(&refused));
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
        &local.delayed_iwants_pending,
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
        &local.topics,
        &local.delayed_iwants_pending,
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

    // Inbound EAGER on registered topic from refused peer: dropped without TopicState;
    // wire PRUNE is protocol-forbidden on registered legacy-compat topics
    // (matching `send_wire_prune_if_capable` and signed/batch PRUNE ingress).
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
            extra_topics: Vec::new(),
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

fn arm_expired_cooling(state: &mut TopicState, peer: PeerId, now: Instant) {
    let past = now - Duration::from_secs(1);
    let mut cooling = PeerCoolingState::new(past);
    cooling.suppressed_until = Some(past);
    cooling.cooldown = Duration::from_secs(5);
    cooling.recovery_probe_in_flight = false;
    cooling.recovery_probe_id = None;
    state.peer_cooling.insert(peer, cooling);
}

#[tokio::test]
async fn filtered_send_releases_recovery_probe_without_cooling_across_all_send_paths() {
    let now = test_now();
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let peer = test_peer_id(11);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);
    let topic = TopicId::new([0xb1; 32]);
    pubsub.set_topic_peers(topic, vec![peer]).await;

    // 1. Bounded send path: admit pre-claim check (call 0), refuse choke point (call 1), then readmit.
    {
        let mut guard = pubsub.topics.write_topic(&topic).await;
        arm_expired_cooling(guard.get_mut(&topic).expect("topic"), peer, now);
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        if *t == topic && *p == peer {
            calls_ref.fetch_add(1, Ordering::AcqRel) != 1
        } else {
            true
        }
    })));
    let outcome = pubsub
        .send_to_peer_bounded_outcome(
            topic,
            peer,
            GossipStreamType::PubSub,
            Bytes::from_static(b"bounded-probe"),
            "EAGER",
            false,
        )
        .await
        .expect("bounded filtered");
    assert_eq!(outcome, PeerSendOutcome::Filtered);
    assert_eq!(transport.send_count_to(peer), 0);
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let cooling = guard
            .get(&topic)
            .expect("topic")
            .peer_cooling
            .get(&peer)
            .expect("cooling preserved without re-suppression");
        assert!(
            !cooling.recovery_probe_in_flight,
            "Filtered bounded send must abandon recovery probe"
        );
        assert!(cooling.recovery_probe_id.is_none());
        assert!(cooling.suppressed_until.is_some_and(|t| t <= now));
    }
    // Readmitted send immediately claims a fresh probe, sends, and clears cooling.
    let next = pubsub
        .send_to_peer_bounded_outcome(
            topic,
            peer,
            GossipStreamType::PubSub,
            Bytes::from_static(b"bounded-readmitted"),
            "EAGER",
            false,
        )
        .await
        .expect("readmitted bounded send");
    assert!(matches!(next, PeerSendOutcome::Sent { .. }));
    assert_eq!(transport.send_count_to(peer), 1);
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let next_cooling = guard
            .get(&topic)
            .expect("topic")
            .peer_cooling
            .get(&peer)
            .expect("cooling state retained");
        assert!(next_cooling.suppressed_until.is_none());
        assert!(!next_cooling.recovery_probe_in_flight);
        assert!(next_cooling.recovery_probe_id.is_none());
    }

    // 2. Fanout (`SendTaskSet::collect_results`) path: admit pre-claim (call 0), refuse choke point (call 1).
    {
        let mut guard = pubsub.topics.write_topic(&topic).await;
        arm_expired_cooling(guard.get_mut(&topic).expect("topic"), peer, now);
    }
    let fanout_calls = Arc::new(AtomicUsize::new(0));
    let fanout_ref = Arc::clone(&fanout_calls);
    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        if *t == topic && *p == peer {
            fanout_ref.fetch_add(1, Ordering::AcqRel) != 1
        } else {
            true
        }
    })));
    let (_, counts, _) = pubsub
        .parallel_send_to_peers(
            topic,
            vec![peer],
            GossipStreamType::PubSub,
            Bytes::from_static(b"fanout-probe"),
            "EAGER",
            false,
        )
        .await;
    assert_eq!(counts.attempted, 1);
    assert_eq!(counts.succeeded, 0);
    assert_eq!(transport.send_count_to(peer), 1);
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let cooling = guard
            .get(&topic)
            .expect("topic")
            .peer_cooling
            .get(&peer)
            .expect("cooling preserved");
        assert!(
            !cooling.recovery_probe_in_flight,
            "Filtered fanout send must abandon recovery probe"
        );
        assert!(cooling.suppressed_until.is_some_and(|t| t <= now));
    }
    let (_, next_counts, _) = pubsub
        .parallel_send_to_peers(
            topic,
            vec![peer],
            GossipStreamType::PubSub,
            Bytes::from_static(b"fanout-readmitted"),
            "EAGER",
            false,
        )
        .await;
    assert_eq!(next_counts.attempted, 1);
    assert_eq!(next_counts.succeeded, 1);
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let next_cooling = guard
            .get(&topic)
            .expect("topic")
            .peer_cooling
            .get(&peer)
            .expect("cooling state retained");
        assert!(next_cooling.suppressed_until.is_none());
        assert!(!next_cooling.recovery_probe_in_flight);
        assert!(next_cooling.recovery_probe_id.is_none());
    }

    // 3. Anti-entropy path: admit peer selection (call 0), refuse choke point (call 1).
    pubsub
        .publish_local(topic, Bytes::from_static(b"ae-probe-payload"))
        .await
        .expect("publish");
    {
        let mut guard = pubsub.topics.write_topic(&topic).await;
        let state = guard.get_mut(&topic).expect("topic");
        state.eager_peers.insert(peer);
        arm_expired_cooling(state, peer, now);
    }
    let ae_calls = Arc::new(AtomicUsize::new(0));
    let ae_ref = Arc::clone(&ae_calls);
    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        if *t == topic && *p == peer {
            ae_ref.fetch_add(1, Ordering::AcqRel) != 1
        } else {
            true
        }
    })));
    let ae_before = transport
        .sent_frames_of_kind_to(peer, MessageKind::AntiEntropy)
        .len();
    pubsub
        .trigger_anti_entropy(topic)
        .await
        .expect("trigger_anti_entropy filtered");
    assert_eq!(
        transport
            .sent_frames_of_kind_to(peer, MessageKind::AntiEntropy)
            .len(),
        ae_before
    );
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let cooling = guard
            .get(&topic)
            .expect("topic")
            .peer_cooling
            .get(&peer)
            .expect("cooling preserved");
        assert!(
            !cooling.recovery_probe_in_flight,
            "Filtered anti-entropy send must abandon recovery probe"
        );
        assert!(cooling.suppressed_until.is_some_and(|t| t <= now));
    }
    pubsub
        .trigger_anti_entropy(topic)
        .await
        .expect("trigger_anti_entropy readmitted");
    assert_eq!(
        transport
            .sent_frames_of_kind_to(peer, MessageKind::AntiEntropy)
            .len(),
        ae_before + 1
    );
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let next_cooling = guard
            .get(&topic)
            .expect("topic")
            .peer_cooling
            .get(&peer)
            .expect("cooling state retained");
        assert!(next_cooling.suppressed_until.is_none());
        assert!(!next_cooling.recovery_probe_in_flight);
        assert!(next_cooling.recovery_probe_id.is_none());
    }
}

#[tokio::test]
async fn reapply_releases_probe_held_by_removed_eager_reply_claim_and_clears_reply_window() {
    let now = test_now();
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let refused = test_peer_id(12);
    let admitted_lazy = test_peer_id(13);
    let reply_window_only = test_peer_id(14);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic = TopicId::new([0xb2; 32]);
    let msg_id = [0xc1; 32];
    let graft_msg_id = [0xc2; 32];
    let cold_msg_id = [0xc3; 32];
    pubsub
        .publish_local(topic, Bytes::from_static(b"cold-relay-body"))
        .await
        .expect("publish");

    let stale_completion = {
        let mut guard = pubsub.topics.write_topic(&topic).await;
        let state = guard.get_mut(&topic).expect("topic");
        state.configured_max_eager_degree = 1;
        state.refresh_preferred_eager_ceiling();
        state.eager_peers.insert(refused);
        state.lazy_peers.insert(admitted_lazy);

        // Attach a live recovery probe to an eager reply claim for `refused`.
        arm_expired_cooling(state, refused, now);
        let (attempt, _) = state
            .claim_send_attempt_at_for(refused, now, false)
            .expect("claim recovery probe");
        assert_eq!(attempt.kind, SendAttemptKind::RecoveryProbe);
        assert!(state.peer_cooling[&refused].recovery_probe_in_flight);
        let token = state.insert_eager_reply_claim(refused, msg_id, now);
        state.attach_probe_to_eager_reply_claim(refused, msg_id, token, &attempt);

        // Also seed a cold-relay withheld entry so newly promoted `admitted_lazy` gets offered it.
        state.pending_ihave.push_back(cold_msg_id);
        let mut cold_header = MessageHeader::new(topic, MessageKind::Eager, 1);
        cold_header.msg_id = cold_msg_id;
        state.message_cache.insert_at(
            cold_msg_id,
            CachedMessage {
                header: cold_header,
                payload: Bytes::from_static(b"cold"),
                origin_auth: None,
                local_origin: false,
                single_sig_only: false,
                inner_proof: None,
                dropped: false,
            },
            now,
        );
        state.queue_lazy_withheld(cold_msg_id, &[], true);

        // Seed a pending graft timer whose reply_window points at `reply_window_only`
        // with a far-future deadline so pulling it in is strictly observable.
        let initial_deadline = now + Duration::from_secs(60);
        state.pending_graft_timers.insert(
            graft_msg_id,
            PendingGraftTimer {
                deadline: initial_deadline,
                current_peer: admitted_lazy,
                current_delay: Duration::from_millis(200),
                fallback_peers: VecDeque::new(),
                attempted_primary: true,
                retry_count: 0,
                reply_window: Some(GraftReplyWindow {
                    peer: reply_window_only,
                    fired_at: now,
                    reply_deadline: initial_deadline,
                }),
            },
        );
        pubsub
            .wave2_graft_timers_pending
            .store(1, Ordering::Release);

        EagerReplyCompletion {
            peer: refused,
            msg_id,
            token,
            own_custody: None,
        }
    };

    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && (*p == refused || *p == reply_window_only))
    })));
    let evicted = pubsub.reapply_topic_peer_filter(topic).await;
    let after_reapply = test_now();
    assert_eq!(evicted, 2);

    // A stale completion arriving after reapply must be ignored.
    complete_eager_reply(
        &pubsub.topics,
        &pubsub.stage_stats,
        &pubsub.send_path_context(),
        topic,
        stale_completion,
        EagerReplyOutcome::Failed,
        SendAttemptResults::default(),
    )
    .await;

    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let state = guard.get(&topic).expect("topic");
        assert!(!state.eager_reply_claims.contains_key(&(refused, msg_id)));
        let cooling = state.peer_cooling.get(&refused).expect("cooling kept");
        assert!(
            !cooling.recovery_probe_in_flight,
            "reapply must abandon probe owned by removed eager_reply_claim"
        );
        assert!(cooling.recovery_probe_id.is_none());

        // Promoted eager peer received pending cold-relay offer.
        assert!(state.eager_peers.contains(&admitted_lazy));
        assert!(state
            .lazy_withheld
            .iter()
            .any(|e| e.msg_id == cold_msg_id && e.targets.contains(&admitted_lazy)));

        // Refused reply_window cleared and deadline strictly pulled in from now + 60s.
        let timer = state.pending_graft_timers.get(&graft_msg_id).expect("kept");
        assert!(timer.reply_window.is_none());
        let initial_deadline = now + Duration::from_secs(60);
        assert!(
            timer.deadline < initial_deadline && timer.deadline <= after_reapply,
            "expected deadline pulled in from {initial_deadline:?} to <= {after_reapply:?}, got {:?}",
            timer.deadline
        );
    }

    // Readmit `refused`: next send claims a fresh probe and delivers.
    pubsub.set_topic_peer_filter(None);
    let outcome = pubsub
        .send_to_peer_bounded_outcome(
            topic,
            refused,
            GossipStreamType::PubSub,
            Bytes::from_static(b"after-readmit"),
            "EAGER",
            false,
        )
        .await
        .expect("readmitted send");
    assert!(matches!(outcome, PeerSendOutcome::Sent { .. }));
    {
        let guard = pubsub.topics.read_topic(&topic).await;
        let next_cooling = guard
            .get(&topic)
            .expect("topic")
            .peer_cooling
            .get(&refused)
            .expect("cooling state retained");
        assert!(next_cooling.suppressed_until.is_none());
        assert!(!next_cooling.recovery_probe_in_flight);
        assert!(next_cooling.recovery_probe_id.is_none());
    }
}

#[tokio::test]
async fn wire_prune_sent_keeps_is_ok_semantics_while_peer_filter_prune_sent_requires_sent() {
    let now = test_now();
    let recv_key = test_signing_key();
    let sender_key = test_signing_key();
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

    let topic = TopicId::new([0xb3; 32]);
    let sender_id = sender.peer_id;

    // With no filter installed, a NotConnected PRUNE still increments `wire_prune_sent`
    // (preserving pre-PR `is_ok()` semantics) while returning `false` for strict `Sent`.
    recv_tr.fail_next_sends_to(sender_id, 1);
    let strict_sent = recv.send_wire_prune_if_capable(topic, sender_id).await;
    assert!(!strict_sent);
    assert_eq!(recv.wave2_stats().wire_prune_sent, 1);
    assert_eq!(recv.wave2_stats().peer_filter_prune_sent, 0);

    // With a filter installed, a NotConnected refused-EAGER PRUNE must NOT increment `peer_filter_prune_sent`.
    recv.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && *p == sender_id)
    })));
    recv_tr.fail_next_sends_to(sender_id, 1);
    let session = saorsa_gossip_transport::AuthenticatedSession {
        peer: sender_id,
        generation: 1,
    };
    let eager = key_cache_eager(&sender_key, topic, 1, b"not-connected-prune");
    let wire: Bytes = postcard::to_stdvec(&eager).expect("wire").into();
    recv.handle_authenticated_message(session, wire)
        .await
        .expect("drop");
    assert_eq!(recv.wave2_stats().wire_prune_sent, 2);
    assert_eq!(recv.wave2_stats().peer_filter_prune_sent, 0);
}

#[tokio::test]
async fn pre_key_cache_filter_covers_v3_full_raw_short_sig_single_sig_and_inbound_precedence() {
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

    let topic = TopicId::new([0xb4; 32]);
    let sender_id = sender.peer_id;
    let session = saorsa_gossip_transport::AuthenticatedSession {
        peer: sender_id,
        generation: 1,
    };

    // Install BOTH filters rejecting this topic/peer to confirm peer-filter precedence.
    recv.set_inbound_topic_filter(Some(Arc::new(move |t| *t != topic)));
    recv.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && *p == sender_id)
    })));

    // 1. v3 Full frame from unknown author: dropped before key_cache::decode / full_in_frames.
    let unknown_eager = key_cache_eager(&unknown_author_key, topic, 1, b"v3-full-unknown");
    let v3_full = key_cache::encode(&unknown_eager, false).expect("encode full");
    let full_before = recv.key_cache_stats().full_in_frames;
    let full_bytes_before = recv.key_cache_stats().full_in_bytes;
    let unknown_peer_id = unknown_author_key.peer_id();
    recv.handle_authenticated_message(session, v3_full)
        .await
        .expect("drop v3 full");
    assert_eq!(recv.key_cache_stats().full_in_frames, full_before);
    assert_eq!(recv.key_cache_stats().full_in_bytes, full_bytes_before);
    assert!(recv
        .key_cache
        .lock()
        .expect("key_cache")
        .lookup(unknown_peer_id)
        .is_none());
    assert_eq!(recv.wave2_stats().peer_filter_inbound_dropped, 1);
    assert_eq!(recv.wave2_stats().peer_filter_prune_sent, 1);
    assert!(!recv.topics.read_topic(&topic).await.contains_key(&topic));

    // 2. Raw postcard frame with non-standard (empty) signature/key lengths:
    // fails `key_cache::inspect_header`, must still drop via fallback header parse before `full_in_frames`.
    let raw_short = GossipMessage {
        header: MessageHeader::new(topic, MessageKind::IHave, 1),
        payload: Some(Bytes::from_static(b"short-sig")),
        signature: Vec::new(),
        public_key: Vec::new(),
    };
    let raw_short_wire: Bytes = postcard::to_stdvec(&raw_short).expect("raw").into();
    recv.handle_authenticated_message(session, raw_short_wire)
        .await
        .expect("drop raw short");
    assert_eq!(recv.key_cache_stats().full_in_frames, full_before);
    assert_eq!(recv.wave2_stats().peer_filter_inbound_dropped, 2);

    // 3. Unsigned control batch op where both `topic_peer_filter` and `inbound_topic_filter` refuse:
    // `topic_peer_filter` runs first and increments `peer_filter_inbound_dropped`.
    let batch_wire = control_batch::encode_control_batch(vec![
        control_batch::HopControlOp::Prune { topic },
        control_batch::HopControlOp::Graft {
            topic,
            msg_id: None,
        },
    ])
    .expect("batch");
    recv.handle_authenticated_message(session, batch_wire)
        .await
        .expect("drop batch");
    assert_eq!(recv.wave2_stats().peer_filter_inbound_dropped, 4);

    // 4. Single-signature frame from refused peer: dropped before single_sig.record_refused or TopicState.
    let ss_wire = single_sig::encode(&topic, b"single-sig-secret").expect("single sig");
    let ss_refused_before = recv.transport.single_sig.snapshot().frames_refused;
    recv.handle_authenticated_message(session, ss_wire)
        .await
        .expect("drop single sig");
    assert_eq!(
        recv.transport.single_sig.snapshot().frames_refused,
        ss_refused_before
    );
    assert_eq!(recv.wave2_stats().peer_filter_inbound_dropped, 5);
    assert!(!recv.topics.read_topic(&topic).await.contains_key(&topic));
}

#[tokio::test]
async fn all_refused_legacy_and_wave2_flushes_do_not_sign_or_loop() {
    let now = test_now();
    let local_key = test_signing_key();
    let wave2_admitted_key = test_signing_key();
    let wave2_refused_key = test_signing_key();
    let legacy_refused = test_peer_id(21);

    let local_tr = RecordingTransport::new(local_key.peer_id());
    let w2_ok_tr = RecordingTransport::new(wave2_admitted_key.peer_id());
    let w2_no_tr = RecordingTransport::new(wave2_refused_key.peer_id());

    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key,
        false,
    );
    let w2_ok = PlumtreePubSub::new_with_task_control(
        wave2_admitted_key.peer_id(),
        Arc::clone(&w2_ok_tr),
        wave2_admitted_key,
        false,
    );
    let w2_no = PlumtreePubSub::new_with_task_control(
        wave2_refused_key.peer_id(),
        Arc::clone(&w2_no_tr),
        wave2_refused_key,
        false,
    );
    negotiate_wave2_pair(&local, &local_tr, &w2_ok, &w2_ok_tr, 1, now).await;
    negotiate_wave2_pair(&local, &local_tr, &w2_no, &w2_no_tr, 1, now).await;

    let legacy_topic = TopicId::new([0xb5; 32]);
    let wave2_topic = TopicId::new([0xb6; 32]);
    let w2_no_id = w2_no.peer_id;
    let w2_ok_id = w2_ok.peer_id;

    // 1. Legacy topic with ONLY a refused lazy peer + refused late_local_offer + refused deferred_iwant.
    local
        .publish_local(legacy_topic, Bytes::from_static(b"legacy-refused"))
        .await
        .expect("publish legacy");
    {
        let mut guard = local.topics.write_topic(&legacy_topic).await;
        let state = guard.get_mut(&legacy_topic).expect("legacy");
        state.lazy_peers.insert(legacy_refused);
        state.late_local_offers.insert(
            legacy_refused,
            LateLocalOffer {
                cutoff: now,
                cursor: None,
                failures: 0,
                next_attempt: None,
            },
        );
        state.outstanding_iwants.insert(
            [0xd1; 32],
            OutstandingIwant {
                peer: legacy_refused,
                requested_at: now,
                retry_pending: true,
                failures: 0,
                retry_not_before: None,
            },
        );
        state.deferred_iwants.push(DeferredIwant {
            peer: legacy_refused,
            msg_ids: vec![[0xd1; 32]],
            requested_at: now,
        });
    }
    local.set_topic_peer_filter(Some(Arc::new(move |_, p| {
        *p != legacy_refused && *p != w2_no_id
    })));

    let send_path = local.send_path_context();
    let mut late_rotation = LateOfferRotation::default();
    let frames_before = local_tr.sent_frames().len();
    let outbound_before = local.stage_stats().outbound_by_topic;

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

    assert_eq!(local_tr.sent_frames().len(), frames_before);
    assert_eq!(
        local.stage_stats().outbound_by_topic.len(),
        outbound_before.len()
    );
    let blocked_after_first = local.wave2_stats().peer_filter_outbound_blocked;
    assert_eq!(blocked_after_first, 3);
    {
        let guard = local.topics.read_topic(&legacy_topic).await;
        let state = guard.get(&legacy_topic).expect("legacy");
        assert!(state.pending_ihave.is_empty());
        assert!(state.late_local_offers.is_empty());
        assert!(state.deferred_iwants.is_empty());
        assert!(state.outstanding_iwants.is_empty());
    }

    // Second legacy flush must NOT replan or re-increment `peer_filter_outbound_blocked`.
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
        local.wave2_stats().peer_filter_outbound_blocked,
        blocked_after_first
    );

    // 2. Wave 2 topic with one admitted and one refused peer (without calling reapply):
    // admitted peer is served, pending_ihave is consumed, and second tick does not loop.
    local
        .publish_local(wave2_topic, Bytes::from_static(b"w2-mixed"))
        .await
        .expect("publish w2");
    {
        let mut guard = local.topics.write_topic(&wave2_topic).await;
        let state = guard.get_mut(&wave2_topic).expect("w2");
        state.lazy_peers.insert(w2_ok_id);
        state.lazy_peers.insert(w2_no_id);
    }
    let w2_ok_before = local_tr.send_count_to(w2_ok_id);
    let w2_no_before = local_tr.send_count_to(w2_no_id);
    local.drive_wave2_flush_at(now, true, 1).await;
    assert_eq!(local_tr.send_count_to(w2_ok_id), w2_ok_before + 1);
    assert_eq!(local_tr.send_count_to(w2_no_id), w2_no_before);
    assert!(local
        .topics
        .read_topic(&wave2_topic)
        .await
        .get(&wave2_topic)
        .expect("w2")
        .pending_ihave
        .is_empty());

    let blocked_after_w2 = local.wave2_stats().peer_filter_outbound_blocked;
    local.drive_wave2_flush_at(now, true, 2).await;
    assert_eq!(
        local.wave2_stats().peer_filter_outbound_blocked,
        blocked_after_w2
    );
}

#[tokio::test]
async fn poisoned_filter_lock_recovers_and_enforces_filter() {
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let refused = test_peer_id(25);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic = TopicId::new([0xb7; 32]);
    let slot = Arc::clone(&pubsub.topic_peer_filter);
    let join = std::thread::spawn(move || {
        let mut guard = slot.write().expect("lock");
        *guard = Some(Arc::new(move |t, p| !(*t == topic && *p == refused)));
        panic!("intentional poison");
    });
    assert!(join.join().is_err());

    // Must recover the poisoned lock and keep refusing rather than failing open.
    assert!(!pubsub.is_topic_peer_admitted(&topic, &refused));

    // Updating the filter also recovers the poisoned lock.
    pubsub.set_topic_peer_filter(None);
    assert!(pubsub.is_topic_peer_admitted(&topic, &refused));
}

#[tokio::test]
async fn cross_topic_batch_final_send_checks_extra_topics_and_rearms_critical_flag() {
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

    let crit_topic = TopicId::new([0xb8; 32]);
    let norm_topic = TopicId::new([0xb9; 32]);
    let peer_id = peer.peer_id;
    local
        .admission
        .registry()
        .register(crit_topic, TopicPriority::Critical);

    // 1. Direct choke-point check on `extra_topics`: primary allowed, extra refused -> Filtered.
    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == norm_topic && *p == peer_id)
    })));
    let frames_before = local_tr.sent_frames().len();
    let outcome = PlumtreePubSub::send_to_peer_with_timeout(
        Arc::clone(&local.transport),
        Arc::clone(&local.egress_limiter),
        Arc::clone(&local.stage_stats),
        Arc::clone(&local.peer_rtt_tracker),
        Arc::clone(&local.wave2_stats),
        Arc::clone(&local.topic_peer_filter),
        PeerSendRequest {
            reservation: None,
            topic: crit_topic,
            extra_topics: vec![norm_topic],
            peer: peer_id,
            stream_type: GossipStreamType::PubSub,
            bytes: Bytes::from_static(b"cross-topic-batch"),
            op: "IHAVE",
            send_timeout: None,
        },
    )
    .await
    .expect("choke point");
    assert_eq!(outcome, PeerSendOutcome::Filtered);
    assert_eq!(local_tr.sent_frames().len(), frames_before);

    // 2. Dropping a Critical cross-topic batch in `spawn_wave2_work_into` re-arms `wave2_critical_ihave_pending`.
    local.set_topic_peer_filter(None);
    local
        .publish_local(crit_topic, Bytes::from_static(b"crit-msg"))
        .await
        .expect("pub crit");
    local
        .publish_local(norm_topic, Bytes::from_static(b"norm-msg"))
        .await
        .expect("pub norm");
    for topic in [crit_topic, norm_topic] {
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
        &local.delayed_iwants_pending,
        &local.wave2_critical_ihave_pending,
        &in_flight_normal_peers,
        WAVE2_FLUSH_MAX_CONCURRENT_SENDS + 32,
        now,
        true,
        1,
    )
    .await;
    assert_eq!(work.batch_tasks.len(), 1);
    assert!(work.batch_tasks[0].is_critical);
    assert!(!local.wave2_critical_ihave_pending.load(Ordering::Acquire));

    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == norm_topic && *p == peer_id)
    })));
    let mut in_flight = tokio::task::JoinSet::new();
    PlumtreePubSub::spawn_wave2_work_into(
        &mut in_flight,
        &mut in_flight_normal_peers,
        &mut in_flight_normal_tasks,
        &local.topics,
        &local.delayed_iwants_pending,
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
    assert!(
        local.wave2_critical_ihave_pending.load(Ordering::Acquire),
        "dropping a Critical batch must re-arm wave2_critical_ihave_pending"
    );
}

#[tokio::test]
async fn refused_graft_timers_settle_fallbacks_and_drop_exhausted_timers() {
    let now = test_now();
    let local_key = test_signing_key();
    let local = local_key.peer_id();
    let refused_1 = test_peer_id(31);
    let refused_2 = test_peer_id(32);
    let admitted = test_peer_id(33);
    let transport = RecordingTransport::new(local);
    let pubsub =
        PlumtreePubSub::new_with_task_control(local, Arc::clone(&transport), local_key, false);

    let topic = TopicId::new([0xba; 32]);
    let msg_with_admitted = [0xe1; 32];
    let msg_all_refused = [0xe2; 32];
    let msg_single_refused = [0xe3; 32];

    {
        let mut guard = pubsub.topics.write_topic(&topic).await;
        let state = guard
            .entry(topic)
            .or_insert_with(|| pubsub.new_topic_state());
        state.pending_graft_timers.insert(
            msg_with_admitted,
            PendingGraftTimer {
                deadline: now,
                current_peer: refused_1,
                current_delay: Duration::from_millis(120),
                fallback_peers: VecDeque::from([
                    (refused_2, Duration::from_millis(150)),
                    (admitted, Duration::from_millis(180)),
                ]),
                attempted_primary: false,
                retry_count: 0,
                reply_window: None,
            },
        );
        state.pending_graft_timers.insert(
            msg_all_refused,
            PendingGraftTimer {
                deadline: now,
                current_peer: refused_1,
                current_delay: Duration::from_millis(120),
                fallback_peers: VecDeque::from([(refused_2, Duration::from_millis(150))]),
                attempted_primary: false,
                retry_count: 0,
                reply_window: None,
            },
        );
        state.pending_graft_timers.insert(
            msg_single_refused,
            PendingGraftTimer {
                deadline: now,
                current_peer: refused_1,
                current_delay: Duration::from_millis(120),
                fallback_peers: VecDeque::new(),
                attempted_primary: true,
                retry_count: 1,
                reply_window: None,
            },
        );
        pubsub
            .wave2_graft_timers_pending
            .store(3, Ordering::Release);
    }

    pubsub.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == topic && (*p == refused_1 || *p == refused_2))
    })));

    let send_path = pubsub.send_path_context();
    let in_flight_normal_peers = HashMap::new();
    let work = PlumtreePubSub::prepare_wave2_flush_work(
        &pubsub.topics,
        &pubsub.transport,
        &pubsub.key_cache,
        &pubsub.stage_stats,
        &send_path,
        &pubsub.confirmed_wave2_sessions,
        &pubsub.wave2_graft_timers_pending,
        &pubsub.delayed_iwants_pending,
        &pubsub.wave2_critical_ihave_pending,
        &in_flight_normal_peers,
        WAVE2_FLUSH_MAX_CONCURRENT_SENDS + 32,
        now,
        true,
        1,
    )
    .await;

    assert!(work.due_grafts.is_empty());
    assert_eq!(pubsub.wave2_stats().peer_filter_outbound_blocked, 3);
    assert_eq!(pubsub.wave2_graft_timers_pending.load(Ordering::Acquire), 1);

    let guard = pubsub.topics.read_topic(&topic).await;
    let state = guard.get(&topic).expect("topic");
    let timer = state
        .pending_graft_timers
        .get(&msg_with_admitted)
        .expect("admitted fallback retained");
    assert_eq!(timer.current_peer, admitted);
    assert!(timer.fallback_peers.is_empty());
    assert!(timer.reply_window.is_none());
    assert!(timer.deadline <= now);
    assert!(!state.pending_graft_timers.contains_key(&msg_all_refused));
    assert!(!state.pending_graft_timers.contains_key(&msg_single_refused));
}

#[test]
fn peer_filter_prune_limiter_bounds_memory_and_cleans_expired_topics_on_rollover() {
    let now = test_now();
    let mut limiter = PeerFilterPruneLimiter::default();
    let peer = test_peer_id(41);

    for idx in 0..MAX_PEER_FILTER_PRUNES_PER_PEER_PER_WINDOW {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&(idx as u64).to_le_bytes());
        assert!(limiter.claim(TopicId::new(bytes), peer, now));
    }
    // 65th distinct topic in the same window is rejected by per-window cap.
    assert!(!limiter.claim(TopicId::new([0xff; 32]), peer, now));
    assert_eq!(
        limiter.peers[&peer].by_topic.len(),
        MAX_PEER_FILTER_PRUNE_TOPICS_PER_PEER
    );

    // After the window expires, rollover purges all expired per-topic stamps.
    let later = now + DUPLICATE_PRUNE_BACKOFF;
    assert!(limiter.claim(TopicId::new([0xfe; 32]), peer, later));
    assert_eq!(limiter.peers[&peer].by_topic.len(), 1);

    // Peer map stays bounded at MAX_PEER_FILTER_PRUNE_PEERS.
    let topic = TopicId::new([0x01; 32]);
    for i in 0..(MAX_PEER_FILTER_PRUNE_PEERS + 10) {
        let mut id = [0u8; 32];
        id[..8].copy_from_slice(&((i as u64) + 1000).to_le_bytes());
        let p = PeerId::new(id);
        assert!(limiter.claim(topic, p, later + Duration::from_millis(i as u64)));
    }
    assert!(limiter.peers.len() <= MAX_PEER_FILTER_PRUNE_PEERS);
}

#[tokio::test]
async fn no_filter_registered_topic_enforcing_limiter_keeps_pending_ihave_when_targets_already_advertised(
) {
    let local_key = test_signing_key();
    let local_tr = RecordingTransport::new(local_key.peer_id());
    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key.clone(),
        false,
    );
    assert!(local.egress_limiter.configure(Some(LeafEgressConfig {
        soft_bytes_per_second: 1024 * 1024,
        hard_bytes_per_second: 2 * 1024 * 1024,
        burst_bytes: 1024 * 1024,
        max_serialized_frame_bytes: 64 * 1024,
        policy: BytePolicy::ShedNormal,
    })));
    assert!(local.egress_limiter.enforcing());

    let peer_a = test_peer_id(51);
    let peer_c = test_peer_id(52);
    let reg_spec = crate::compat::SignedKvTopic::new(
        "fixture/2872-reg-nofilter",
        crate::compat::SignedKvFamily::Delta,
        1,
        [local_key.peer_id(), peer_a, peer_c],
    )
    .expect("reg spec");
    let reg_topic = reg_spec.topic();
    local
        .legacy_migration()
        .register(reg_spec)
        .expect("register");

    // Seed a pending IHAVE batch whose sole remaining lazy peer `peer_a` was
    // already advertised (e.g. a second peer was byte-deferred and then left).
    let msg_id = [0xf1; 32];
    {
        let mut guard = local.topics.write_topic(&reg_topic).await;
        let state = guard
            .entry(reg_topic)
            .or_insert_with(|| local.new_topic_state());
        state.lazy_peers.insert(peer_a);
        state.pending_ihave.push_back(msg_id);
        state.record_ihave_handoff(&[msg_id], peer_a);
    }

    let send_path = local.send_path_context();
    let mut late_rotation = LateOfferRotation::default();
    let frames_before = local_tr.sent_frames().len();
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

    // With NO filter installed, pre-PR behaviour keeps the batch pending so a
    // peer joining next still receives the IHAVE.
    assert_eq!(local_tr.sent_frames().len(), frames_before);
    {
        let guard = local.topics.read_topic(&reg_topic).await;
        let state = guard.get(&reg_topic).expect("reg topic");
        assert_eq!(state.pending_ihave.len(), 1);
        assert_eq!(state.pending_ihave[0], msg_id);
    }

    // A newly joined peer still receives the pending IHAVE and completes the batch.
    {
        let mut guard = local.topics.write_topic(&reg_topic).await;
        guard
            .get_mut(&reg_topic)
            .expect("reg topic")
            .lazy_peers
            .insert(peer_c);
    }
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
            .sent_frames_of_kind_to(peer_c, MessageKind::IHave)
            .len(),
        1
    );
    assert!(local
        .topics
        .read_topic(&reg_topic)
        .await
        .get(&reg_topic)
        .expect("reg topic")
        .pending_ihave
        .is_empty());

    // Contrast: when a filter IS installed and refuses all targets on a
    // registered topic (`blocked > 0`), the batch IS consumed rather than looping.
    let msg_id_2 = [0xf2; 32];
    let refused = test_peer_id(53);
    local.set_topic_peer_filter(Some(Arc::new(move |t, p| {
        !(*t == reg_topic && *p == refused)
    })));
    {
        let mut guard = local.topics.write_topic(&reg_topic).await;
        let state = guard.get_mut(&reg_topic).expect("reg topic");
        state.lazy_peers.clear();
        state.lazy_peers.insert(refused);
        state.pending_ihave.push_back(msg_id_2);
    }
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
        local.wave2_stats().peer_filter_outbound_blocked,
        blocked_before + 1
    );
    assert!(local
        .topics
        .read_topic(&reg_topic)
        .await
        .get(&reg_topic)
        .expect("reg topic")
        .pending_ihave
        .is_empty());
}

#[tokio::test]
async fn wave2_all_refused_lazy_peers_consume_batch_and_refused_peers_do_not_starve_lazy_sample() {
    let now = test_now();
    let local_key = test_signing_key();
    let local_tr = RecordingTransport::new(local_key.peer_id());
    let local = PlumtreePubSub::new_with_task_control(
        local_key.peer_id(),
        Arc::clone(&local_tr),
        local_key,
        false,
    );

    // Negotiate Wave 2 with (WAVE2_D_LAZY_CAP + 2) refused peers and 2 admitted peers.
    let refused_count = WAVE2_D_LAZY_CAP + 2;
    let mut w2_refused_ids = Vec::with_capacity(refused_count);
    for _ in 0..refused_count {
        let key = test_signing_key();
        let tr = RecordingTransport::new(key.peer_id());
        let peer =
            PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&tr), key, false);
        negotiate_wave2_pair(&local, &local_tr, &peer, &tr, 1, now).await;
        w2_refused_ids.push(peer.peer_id);
    }
    let mut w2_admitted_ids = Vec::with_capacity(2);
    for _ in 0..2 {
        let key = test_signing_key();
        let tr = RecordingTransport::new(key.peer_id());
        let peer =
            PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&tr), key, false);
        negotiate_wave2_pair(&local, &local_tr, &peer, &tr, 1, now).await;
        w2_admitted_ids.push(peer.peer_id);
    }

    let legacy_refused_ids: Vec<PeerId> = (0..refused_count)
        .map(|i| test_peer_id(100 + i as u8))
        .collect();
    let legacy_admitted_ids = vec![test_peer_id(120), test_peer_id(121)];

    let refused_set: HashSet<PeerId> = w2_refused_ids
        .iter()
        .chain(legacy_refused_ids.iter())
        .copied()
        .collect();
    let refused_filter_set = refused_set.clone();
    local.set_topic_peer_filter(Some(Arc::new(move |_, p| !refused_filter_set.contains(p))));

    // 1. Wave 2 topic whose ONLY unsigned IHAVE targets are refused lazy peers:
    // batch must be consumed on the first tick, blocked counted, and no stall/loop.
    let w2_only_refused_topic = TopicId::new([0xc1; 32]);
    local
        .publish_local(
            w2_only_refused_topic,
            Bytes::from_static(b"w2-only-refused"),
        )
        .await
        .expect("publish w2 only refused");
    {
        let mut guard = local.topics.write_topic(&w2_only_refused_topic).await;
        let state = guard
            .get_mut(&w2_only_refused_topic)
            .expect("w2 only refused");
        state.lazy_peers.insert(w2_refused_ids[0]);
        state.lazy_peers.insert(w2_refused_ids[1]);
    }
    let frames_before = local_tr.sent_frames().len();
    let blocked_before = local.wave2_stats().peer_filter_outbound_blocked;
    local.drive_wave2_flush_at(now, true, 1).await;
    assert_eq!(local_tr.sent_frames().len(), frames_before);
    assert_eq!(
        local.wave2_stats().peer_filter_outbound_blocked,
        blocked_before + 2
    );
    assert!(local
        .topics
        .read_topic(&w2_only_refused_topic)
        .await
        .get(&w2_only_refused_topic)
        .expect("w2 only refused")
        .pending_ihave
        .is_empty());
    // Second tick must not re-increment blocked counter.
    let blocked_after_only_refused = local.wave2_stats().peer_filter_outbound_blocked;
    local.drive_wave2_flush_at(now, true, 2).await;
    assert_eq!(
        local.wave2_stats().peer_filter_outbound_blocked,
        blocked_after_only_refused
    );

    // 2. Wave 2 Normal-priority topic with > WAVE2_D_LAZY_CAP refused lazy peers
    // plus 2 admitted lazy peers: refused peers must NOT starve admitted peers out
    // of the D_lazy sample or mark them advertised unsent.
    let w2_mixed_topic = TopicId::new([0xc2; 32]);
    local
        .publish_local(w2_mixed_topic, Bytes::from_static(b"w2-sample-starvation"))
        .await
        .expect("publish w2 mixed");
    {
        let mut guard = local.topics.write_topic(&w2_mixed_topic).await;
        let state = guard.get_mut(&w2_mixed_topic).expect("w2 mixed");
        for &p in &w2_refused_ids {
            state.lazy_peers.insert(p);
        }
        for &p in &w2_admitted_ids {
            state.lazy_peers.insert(p);
        }
    }
    let w2_admitted_before: Vec<usize> = w2_admitted_ids
        .iter()
        .map(|p| local_tr.send_count_to(*p))
        .collect();
    let w2_refused_before: Vec<usize> = w2_refused_ids
        .iter()
        .map(|p| local_tr.send_count_to(*p))
        .collect();
    local.drive_wave2_flush_at(now, true, 3).await;
    for (idx, p) in w2_admitted_ids.iter().enumerate() {
        assert_eq!(
            local_tr.send_count_to(*p),
            w2_admitted_before[idx] + 1,
            "admitted Wave 2 lazy peer {idx} must be sampled and served"
        );
    }
    for (idx, p) in w2_refused_ids.iter().enumerate() {
        assert_eq!(local_tr.send_count_to(*p), w2_refused_before[idx]);
    }
    assert!(local
        .topics
        .read_topic(&w2_mixed_topic)
        .await
        .get(&w2_mixed_topic)
        .expect("w2 mixed")
        .pending_ihave
        .is_empty());

    // 3. Unregistered legacy topic with > WAVE2_D_LAZY_CAP refused lazy peers
    // plus 2 admitted legacy lazy peers: both admitted peers must be served.
    let legacy_mixed_topic = TopicId::new([0xc3; 32]);
    local
        .publish_local(legacy_mixed_topic, Bytes::from_static(b"legacy-sample"))
        .await
        .expect("publish legacy mixed");
    {
        let mut guard = local.topics.write_topic(&legacy_mixed_topic).await;
        let state = guard.get_mut(&legacy_mixed_topic).expect("legacy mixed");
        for &p in &legacy_refused_ids {
            state.lazy_peers.insert(p);
        }
        for &p in &legacy_admitted_ids {
            state.lazy_peers.insert(p);
        }
    }
    let send_path = local.send_path_context();
    let mut late_rotation = LateOfferRotation::default();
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
    for p in &legacy_admitted_ids {
        assert_eq!(
            local_tr
                .sent_frames_of_kind_to(*p, MessageKind::IHave)
                .len(),
            1,
            "admitted legacy lazy peer must not be starved by refused peers"
        );
    }
    for p in &legacy_refused_ids {
        assert_eq!(local_tr.send_count_to(*p), 0);
    }
    assert!(local
        .topics
        .read_topic(&legacy_mixed_topic)
        .await
        .get(&legacy_mixed_topic)
        .expect("legacy mixed")
        .pending_ihave
        .is_empty());
}
