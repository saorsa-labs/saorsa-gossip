use super::tests::{test_signing_key, RecordingTransport};
use super::wave1_136_tests::negotiate_wave2_pair;
use super::*;
use saorsa_gossip_identity::MlDsaKeyPair;
use saorsa_gossip_transport::AuthenticatedSession;

const ENVELOPE_MAGIC: &[u8; 6] = b"X0XV4E";
const AGENT_ENVELOPE_MAGIC: &[u8; 6] = b"X0XV4A";
const ENVELOPE_DOMAIN: &[u8] = b"test-x0xv4e";
const ML_DSA_65_SIGNATURE_BYTES: usize = 3_309;

struct Node {
    ps: PlumtreePubSub<RecordingTransport>,
    tr: Arc<RecordingTransport>,
}

impl Node {
    fn new(single_sig: bool) -> Self {
        let key = test_signing_key();
        let tr = RecordingTransport::new(key.peer_id());
        let ps = PlumtreePubSub::new_with_task_control(key.peer_id(), Arc::clone(&tr), key, false);
        ps.set_content_bound_msg_id_policy(ContentBoundMsgIdPolicy::PublishV3);
        if single_sig {
            ps.set_single_signature_enabled(true);
        }
        Self { ps, tr }
    }

    fn legacy() -> Self {
        let node = Self::new(false);
        node.ps.set_wave2_capabilities_enabled(false);
        node.ps
            .set_content_bound_msg_id_policy(ContentBoundMsgIdPolicy::AcceptOnly);
        node
    }

    fn id(&self) -> PeerId {
        self.ps.peer_id
    }

    fn frames_to(&self, peer: PeerId) -> Vec<Bytes> {
        self.tr
            .sent_frames()
            .into_iter()
            .filter(|(to, _, bytes)| {
                *to == peer
                    && !inspect_message_header(bytes).is_some_and(|header| header.hop_local_control)
            })
            .map(|(_, _, bytes)| bytes)
            .collect()
    }

    fn all_frames_to(&self, peer: PeerId) -> Vec<Bytes> {
        self.tr
            .sent_frames()
            .into_iter()
            .filter(|(to, _, _)| *to == peer)
            .map(|(_, _, bytes)| bytes)
            .collect()
    }

    async fn receive_from(&self, sender: &Node, frame: Bytes) -> Result<()> {
        let result = self
            .ps
            .handle_authenticated_message(
                AuthenticatedSession {
                    peer: sender.id(),
                    generation: 1,
                },
                frame,
            )
            .await;
        settle().await;
        result
    }

    async fn set_peers(&self, topic: TopicId, eager: &[PeerId], lazy: &[PeerId]) {
        let mut guard = self.ps.topics.write_topic(&topic).await;
        let state = guard
            .entry(topic)
            .or_insert_with(|| self.ps.new_topic_state());
        state.eager_peers.clear();
        state.lazy_peers.clear();
        state.eager_peers.extend(eager.iter().copied());
        state.lazy_peers.extend(lazy.iter().copied());
    }

    async fn has_seen(&self, topic: TopicId, msg_id: &MessageIdType) -> bool {
        let guard = self.ps.topics.read_topic(&topic).await;
        guard
            .get(&topic)
            .is_some_and(|state| state.has_message(msg_id))
    }

    async fn cached_single_sig_only(&self, topic: TopicId, msg_id: &MessageIdType) -> Option<bool> {
        let guard = self.ps.topics.read_topic(&topic).await;
        guard.get(&topic).and_then(|state| {
            state
                .message_cache
                .lru
                .peek(msg_id)
                .map(|entry| entry.message.single_sig_only)
        })
    }

    fn invalid_score_for(&self, topic: TopicId, peer: PeerId) -> f64 {
        self.ps
            .peer_scoring()
            .snapshot()
            .into_iter()
            .find(|row| row.peer_id == peer.to_string() && row.topic_id == topic.to_string())
            .map_or(0.0, |row| row.p4_invalid_messages)
    }
}

async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

async fn pair(a: &Node, b: &Node) {
    negotiate_wave2_pair(&a.ps, &a.tr, &b.ps, &b.tr, 1, Instant::now()).await;
}

fn now_secs() -> u64 {
    PlumtreePubSub::<RecordingTransport>::current_unix_secs()
}

fn signed_bytes(topic: TopicId, claimed: PeerId, ts: u64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(ENVELOPE_DOMAIN);
    out.extend_from_slice(&topic.to_bytes());
    out.extend_from_slice(claimed.as_bytes());
    out.extend_from_slice(&ts.to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn seal(key: &MlDsaKeyPair, claimed: PeerId, topic: TopicId, ts: u64, body: &[u8]) -> Bytes {
    let signature = key
        .sign(&signed_bytes(topic, claimed, ts, body))
        .expect("inner sign");
    assert_eq!(signature.len(), ML_DSA_65_SIGNATURE_BYTES);
    let mut out = Vec::new();
    out.extend_from_slice(ENVELOPE_MAGIC);
    out.extend_from_slice(claimed.as_bytes());
    out.extend_from_slice(&ts.to_le_bytes());
    out.extend_from_slice(&u32::try_from(body.len()).expect("len").to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&signature);
    out.into()
}

const ENVELOPE_FIXED_NON_CRYPTO: usize = 6 + 8 + 4;
const ENVELOPE_KEY_REF: usize = 32;

struct EnvelopeValidator {
    keys: HashMap<PeerId, Vec<u8>>,
    calls: AtomicUsize,
}

impl EnvelopeValidator {
    fn new(keys: &[&MlDsaKeyPair]) -> Arc<Self> {
        Arc::new(Self {
            keys: keys
                .iter()
                .map(|key| (key.peer_id(), key.public_key().to_vec()))
                .collect(),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn check(&self, topic: &TopicId, payload: &[u8]) -> Option<PeerId> {
        let rest = payload.strip_prefix(ENVELOPE_MAGIC)?;
        let (claimed, rest) = rest.split_at_checked(32)?;
        let claimed = PeerId::new(claimed.try_into().ok()?);
        let (ts, rest) = rest.split_at_checked(8)?;
        let ts = u64::from_le_bytes(ts.try_into().ok()?);
        let (len, rest) = rest.split_at_checked(4)?;
        let len = usize::try_from(u32::from_le_bytes(len.try_into().ok()?)).ok()?;
        let (body, signature) = rest.split_at_checked(len)?;
        if signature.len() != ML_DSA_65_SIGNATURE_BYTES
            || !single_sig::is_timestamp_fresh(ts, now_secs())
        {
            return None;
        }
        let public_key = self.keys.get(&claimed)?;
        MlDsaKeyPair::verify(
            public_key,
            &signed_bytes(*topic, claimed, ts, body),
            signature,
        )
        .ok()?
        .then_some(claimed)
    }
}

impl InnerSignatureValidator for EnvelopeValidator {
    fn verify(&self, topic: &TopicId, payload: &[u8]) -> InnerVerdict {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.check(topic, payload) {
            Some(origin) => InnerVerdict::Valid {
                origin: *origin.as_bytes(),
            },
            None => InnerVerdict::Invalid,
        }
    }
}

fn register(nodes: &[&Node], topic: TopicId, validator: &Arc<EnvelopeValidator>) {
    for node in nodes {
        node.ps
            .register_inner_signature_validator(topic, Arc::clone(validator) as Arc<_>);
    }
}

fn content_id(topic: TopicId, payload: &[u8]) -> MessageIdType {
    MessageHeader::calculate_content_bound_msg_id(&topic, blake3::hash(payload).as_bytes())
}

fn signed_v3_raw(key: &MlDsaKeyPair, topic: TopicId, payload: &Bytes) -> Bytes {
    let mut header = MessageHeader::new(topic, MessageKind::Eager, 10);
    header.seal_content_bound_v3(Some(payload), now_secs());
    let signature = key
        .sign(&postcard::to_stdvec(&header).expect("header"))
        .expect("sign");
    postcard::to_stdvec(&GossipMessage {
        header,
        payload: Some(payload.clone()),
        signature,
        public_key: key.public_key().to_vec(),
    })
    .expect("raw")
    .into()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn offers(frame: &[u8], msg_id: &MessageIdType, payload: &[u8]) -> bool {
    if contains(frame, payload) {
        return true;
    }
    if !contains(frame, msg_id) {
        return false;
    }
    match control_batch::decode_control_batch(frame) {
        Ok(batch) => batch.ops.iter().any(|op| op.op_label() != "IDONTWANT"),
        Err(_) => true,
    }
}

fn sgss(frame: &[u8]) -> bool {
    let inner = key_cache::strip_priority_hint(frame).map_or(frame, |(_, inner)| inner);
    single_sig::is_single_sig(inner)
}

struct Mesh {
    origin_key: MlDsaKeyPair,
    validator: Arc<EnvelopeValidator>,
    topic: TopicId,
    a: Node,
    b: Node,
    c: Node,
}

async fn three_node_mesh() -> Mesh {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0xd3; 32]);
    let a = Node::new(true);
    let b = Node::new(true);
    let c = Node::new(true);
    pair(&a, &b).await;
    pair(&b, &c).await;
    register(&[&a, &b, &c], topic, &validator);
    b.set_peers(topic, &[c.id()], &[]).await;
    Mesh {
        origin_key,
        validator,
        topic,
        a,
        b,
        c,
    }
}

async fn assert_rejected_not_seen(
    mesh: &Mesh,
    frame: Bytes,
    rx: &mut mpsc::UnboundedReceiver<(PeerId, Bytes)>,
) {
    let (topic, payload) = single_sig::decode(&frame).expect("structurally valid");
    let forged_id = content_id(topic, payload);
    let calls_before = mesh.validator.calls();
    assert!(mesh.b.receive_from(&mesh.a, frame.clone()).await.is_err());
    assert!(rx.try_recv().is_err(), "forged frame delivered");
    assert!(
        !mesh.b.has_seen(topic, &forged_id).await,
        "forged id marked seen"
    );
    assert_eq!(
        mesh.b.cached_single_sig_only(topic, &forged_id).await,
        None,
        "forged frame cached"
    );
    assert!(
        mesh.b.frames_to(mesh.c.id()).is_empty(),
        "forged frame forwarded"
    );
    assert!(mesh.b.receive_from(&mesh.a, frame).await.is_err());
    assert_eq!(
        mesh.validator.calls(),
        calls_before + 2,
        "a rejected frame must be re-verified, never short-circuited as seen"
    );
}

#[tokio::test]
async fn forgery_payload_flip_is_never_delivered_cached_forwarded_or_seen() {
    let mesh = three_node_mesh().await;
    let mut rx = mesh.b.ps.subscribe_ready(mesh.topic).await;
    let envelope = seal(
        &mesh.origin_key,
        mesh.origin_key.peer_id(),
        mesh.topic,
        now_secs(),
        b"genuine body",
    );
    let mut flipped = envelope.to_vec();
    let body_at = ENVELOPE_FIXED_NON_CRYPTO + ENVELOPE_KEY_REF;
    flipped[body_at] ^= 0x01;
    let forged = single_sig::encode(&mesh.topic, &flipped).expect("encode");
    assert_rejected_not_seen(&mesh, forged, &mut rx).await;
    assert_eq!(mesh.b.ps.single_signature_stats().frames_invalid, 2);
    assert!(mesh.b.invalid_score_for(mesh.topic, mesh.a.id()) > 0.0);

    let genuine = single_sig::encode(&mesh.topic, &envelope).expect("encode");
    mesh.b
        .receive_from(&mesh.a, genuine)
        .await
        .expect("genuine accepted");
    let (from, delivered) = rx.try_recv().expect("genuine delivered");
    assert_eq!((from, delivered), (mesh.a.id(), envelope));
    let forwarded = mesh.b.frames_to(mesh.c.id());
    assert_eq!(forwarded.len(), 1);
    assert!(sgss(&forwarded[0]));
}

#[tokio::test]
async fn forgery_topic_swap_is_rejected_by_topic_binding() {
    let mesh = three_node_mesh().await;
    let other = TopicId::new([0xee; 32]);
    register(&[&mesh.b], other, &mesh.validator);
    mesh.b.set_peers(other, &[mesh.c.id()], &[]).await;
    let mut rx = mesh.b.ps.subscribe_ready(other).await;
    let envelope = seal(
        &mesh.origin_key,
        mesh.origin_key.peer_id(),
        mesh.topic,
        now_secs(),
        b"bound to topic",
    );
    let swapped = single_sig::encode(&other, &envelope).expect("encode");
    assert_rejected_not_seen(&mesh, swapped, &mut rx).await;
}

#[tokio::test]
async fn forgery_cross_topic_replay_of_delivered_payload_is_rejected() {
    let mesh = three_node_mesh().await;
    let other = TopicId::new([0xef; 32]);
    register(&[&mesh.b], other, &mesh.validator);
    let mut original_rx = mesh.b.ps.subscribe_ready(mesh.topic).await;
    let envelope = seal(
        &mesh.origin_key,
        mesh.origin_key.peer_id(),
        mesh.topic,
        now_secs(),
        b"replayed",
    );
    mesh.b
        .receive_from(
            &mesh.a,
            single_sig::encode(&mesh.topic, &envelope).expect("encode"),
        )
        .await
        .expect("original accepted");
    assert!(original_rx.try_recv().is_ok());
    let forwarded_before = mesh.b.frames_to(mesh.c.id()).len();
    mesh.b.set_peers(other, &[mesh.c.id()], &[]).await;
    let mut rx = mesh.b.ps.subscribe_ready(other).await;
    let replay = single_sig::encode(&other, &envelope).expect("encode");
    let replay_id = content_id(other, &envelope);
    assert!(mesh.b.receive_from(&mesh.a, replay).await.is_err());
    assert!(rx.try_recv().is_err());
    assert!(!mesh.b.has_seen(other, &replay_id).await);
    assert_eq!(mesh.b.frames_to(mesh.c.id()).len(), forwarded_before);
}

#[tokio::test]
async fn forgery_origin_claim_with_another_key_is_invalid() {
    let mesh = three_node_mesh().await;
    let impostor = test_signing_key();
    let mut rx = mesh.b.ps.subscribe_ready(mesh.topic).await;
    let forged_envelope = seal(
        &impostor,
        mesh.origin_key.peer_id(),
        mesh.topic,
        now_secs(),
        b"pretend",
    );
    assert_eq!(
        mesh.validator.verify(&mesh.topic, &forged_envelope),
        InnerVerdict::Invalid
    );
    let forged = single_sig::encode(&mesh.topic, &forged_envelope).expect("encode");
    assert_rejected_not_seen(&mesh, forged, &mut rx).await;
}

#[tokio::test]
async fn topic_without_inner_validator_refuses_unsigned_frames() {
    let mesh = three_node_mesh().await;
    let unvalidated = TopicId::new([0x0f; 32]);
    mesh.b.set_peers(unvalidated, &[mesh.c.id()], &[]).await;
    let mut rx = mesh.b.ps.subscribe_ready(unvalidated).await;
    let envelope = seal(
        &mesh.origin_key,
        mesh.origin_key.peer_id(),
        unvalidated,
        now_secs(),
        b"no validator",
    );
    let frame = single_sig::encode(&unvalidated, &envelope).expect("encode");
    assert!(mesh.b.receive_from(&mesh.a, frame).await.is_err());
    assert!(rx.try_recv().is_err());
    assert!(
        !mesh
            .b
            .has_seen(unvalidated, &content_id(unvalidated, &envelope))
            .await
    );
    assert!(mesh.b.frames_to(mesh.c.id()).is_empty());
    assert_eq!(mesh.validator.calls(), 0);
    assert_eq!(mesh.b.ps.single_signature_stats().frames_refused, 1);
    assert!(mesh.b.invalid_score_for(unvalidated, mesh.a.id()) > 0.0);
}

#[tokio::test]
async fn inbound_sgss_from_non_negotiated_or_sessionless_peer_is_refused() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x44; 32]);
    let on = Node::new(true);
    let off = Node::new(false);
    let on_receiver = Node::new(true);
    pair(&on, &off).await;
    pair(&off, &on_receiver).await;
    register(&[&on, &off, &on_receiver], topic, &validator);
    let envelope = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"refused",
    );
    let frame = single_sig::encode(&topic, &envelope).expect("encode");

    let mut off_rx = off.ps.subscribe_ready(topic).await;
    assert!(
        off.receive_from(&on, frame.clone()).await.is_err(),
        "default-off receiver"
    );
    assert!(off_rx.try_recv().is_err());

    let mut on_rx = on_receiver.ps.subscribe_ready(topic).await;
    assert!(
        on_receiver.receive_from(&off, frame.clone()).await.is_err(),
        "sender never advertised CAP_SINGLE_SIG_V1"
    );
    assert!(
        on_receiver
            .ps
            .handle_message(on.id(), frame.clone())
            .await
            .is_err(),
        "sessionless SGSS"
    );
    let mut hinted = key_cache::PRIORITY_HINT_MARKER.to_vec();
    hinted.push(2);
    hinted.extend_from_slice(&frame);
    assert!(on_receiver
        .ps
        .handle_message(on.id(), hinted.into())
        .await
        .is_err());
    assert!(on_rx.try_recv().is_err());
    assert_eq!(validator.calls(), 0);
    assert!(
        !on_receiver
            .has_seen(topic, &content_id(topic, &envelope))
            .await
    );
}

#[tokio::test]
async fn non_negotiated_link_receives_golden_identical_signed_bytes() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x61; 32]);
    let a = Node::new(true);
    let b = Node::new(true);
    let old = Node::new(false);
    pair(&a, &b).await;
    pair(&a, &old).await;
    let envelope = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"golden",
    );
    let raw = signed_v3_raw(&a.ps.signing_key, topic, &envelope);

    let golden =
        a.ps.wire_bytes_for_peer(old.id(), &raw, TopicPriority::Normal);
    register(&[&a], topic, &validator);
    let with_feature =
        a.ps.wire_bytes_for_peer(old.id(), &raw, TopicPriority::Normal);
    assert_eq!(with_feature, golden, "non-negotiated peer bytes changed");
    assert!(!sgss(&with_feature));
    assert!(sgss(&a.ps.wire_bytes_for_peer(
        b.id(),
        &raw,
        TopicPriority::Normal
    )));

    a.set_peers(topic, &[b.id(), old.id()], &[]).await;
    a.ps.publish_local(topic, envelope.clone())
        .await
        .expect("publish");
    let to_old = a.frames_to(old.id());
    assert_eq!(to_old.len(), 1);
    let cached = {
        let guard = a.ps.topics.read_topic(&topic).await;
        let entry = guard
            .get(&topic)
            .and_then(|state| {
                state
                    .message_cache
                    .lru
                    .peek(&content_id(topic, &envelope))
                    .cloned()
            })
            .expect("origin cached");
        entry.message
    };
    let origin_auth = cached
        .origin_auth
        .as_ref()
        .expect("origin keeps signed copy");
    let published_raw: Bytes = postcard::to_stdvec(&GossipMessage {
        header: cached.header.clone(),
        payload: Some(cached.payload.clone()),
        signature: origin_auth.signature.clone(),
        public_key: origin_auth.public_key.to_vec(),
    })
    .expect("raw")
    .into();
    a.ps.unregister_inner_signature_validator(&topic);
    let golden_published =
        a.ps.wire_bytes_for_peer(old.id(), &published_raw, TopicPriority::Normal);
    assert_eq!(to_old[0], golden_published);
    let to_b = a.frames_to(b.id());
    assert_eq!(to_b.len(), 1);
    assert!(sgss(&to_b[0]));

    let mut old_rx = old.ps.subscribe_ready(topic).await;
    old.receive_from(&a, to_old[0].clone())
        .await
        .expect("old peer accepts signed copy");
    assert_eq!(old_rx.try_recv().expect("delivered").1, envelope);
}

#[tokio::test]
async fn unconfirmed_capabilities_keep_signed_frames() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x62; 32]);
    let a = Node::new(true);
    let b_key = test_signing_key();
    let b_id = b_key.peer_id();
    register(&[&a], topic, &validator);
    a.tr.set_session(b_id, 1);
    let session = AuthenticatedSession {
        peer: b_id,
        generation: 1,
    };
    let now = Instant::now();
    let local_caps = {
        let mut cache = a.ps.key_cache.lock().expect("kc");
        cache.observe_session(session, now);
        while let Some(control) = cache.next_control(session, now) {
            cache.control_result(session, &control, true);
        }
        cache.received_hello(session);
        cache
            .received_capabilities(
                session,
                key_cache::LOCAL_WAVE2_CAPS | key_cache::CAP_SINGLE_SIG_V1,
                None,
            )
            .expect("caps");
        cache.local_caps()
    };
    assert!(a
        .ps
        .peer_can_accept_cap_session(Some(session), key_cache::SINGLE_SIG_SESSION_CAPS));
    assert!(!a
        .ps
        .peer_supports_cap(b_id, key_cache::SINGLE_SIG_SESSION_CAPS));
    let envelope = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"unconfirmed",
    );
    let raw = signed_v3_raw(&a.ps.signing_key, topic, &envelope);
    assert!(!sgss(&a.ps.wire_bytes_for_peer(
        b_id,
        &raw,
        TopicPriority::Normal
    )));

    a.ps.key_cache
        .lock()
        .expect("kc")
        .received_capabilities(
            session,
            key_cache::LOCAL_WAVE2_CAPS | key_cache::CAP_SINGLE_SIG_V1,
            Some(local_caps),
        )
        .expect("confirmation");
    assert!(sgss(&a.ps.wire_bytes_for_peer(
        b_id,
        &raw,
        TopicPriority::Normal
    )));
}

#[tokio::test]
async fn relay_with_unsigned_only_copy_never_serves_non_negotiated_peers() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x63; 32]);
    let origin = Node::new(true);
    let relay = Node::new(true);
    let new_eager = Node::new(true);
    let new_lazy = Node::new(true);
    let old_eager = Node::new(false);
    let old_lazy = Node::new(false);
    let legacy_lazy = Node::legacy();
    for peer in [
        &origin,
        &new_eager,
        &new_lazy,
        &old_eager,
        &old_lazy,
        &legacy_lazy,
    ] {
        pair(&relay, peer).await;
    }
    register(&[&origin, &relay, &new_eager, &new_lazy], topic, &validator);
    origin.set_peers(topic, &[relay.id()], &[]).await;
    relay
        .set_peers(
            topic,
            &[new_eager.id(), old_eager.id()],
            &[new_lazy.id(), old_lazy.id(), legacy_lazy.id()],
        )
        .await;

    let envelope = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"relay me",
    );
    let msg_id = content_id(topic, &envelope);
    origin
        .ps
        .publish_local(topic, envelope.clone())
        .await
        .expect("publish");
    let to_relay = origin.frames_to(relay.id());
    assert_eq!(to_relay.len(), 1);
    assert!(sgss(&to_relay[0]));
    relay
        .receive_from(&origin, to_relay[0].clone())
        .await
        .expect("relay accepts");
    assert_eq!(
        relay.cached_single_sig_only(topic, &msg_id).await,
        Some(true)
    );

    let to_new = relay.frames_to(new_eager.id());
    assert_eq!(to_new.len(), 1);
    assert!(sgss(&to_new[0]));
    assert!(
        relay.frames_to(old_eager.id()).is_empty(),
        "old eager peer got a frame"
    );
    let unservable_after_forward = relay.ps.single_signature_stats().unservable;
    assert!(unservable_after_forward >= 1);

    relay.ps.drive_wave2_flush_at(Instant::now(), true, 0).await;
    settle().await;
    let mut late_rotation = LateOfferRotation::default();
    PlumtreePubSub::<RecordingTransport>::flush_ihave_batches(
        &relay.ps.topics,
        &relay.ps.transport,
        &relay.ps.signing_key,
        &relay.ps.stage_stats,
        &relay.ps.outbound_budgets,
        IhaveFlushEnv {
            send_path: &relay.ps.send_path_context(),
            egress_limiter: &relay.ps.egress_limiter,
            late_rotation: &mut late_rotation,
        },
    )
    .await;
    assert!(
        relay
            .all_frames_to(new_lazy.id())
            .iter()
            .any(|frame| contains(frame, &msg_id)),
        "negotiated lazy peer must still be offered the id"
    );
    for old in [&old_eager, &old_lazy, &legacy_lazy] {
        assert!(
            relay
                .all_frames_to(old.id())
                .iter()
                .all(|frame| !offers(frame, &msg_id, &envelope)),
            "non-negotiated peer was teased with an unservable id"
        );
    }

    relay
        .ps
        .handle_iwant(old_lazy.id(), topic, vec![msg_id])
        .await
        .expect("iwant handled");
    assert!(relay
        .frames_to(old_lazy.id())
        .iter()
        .all(|frame| !contains(frame, &envelope)));
    assert!(relay.ps.single_signature_stats().unservable > unservable_after_forward);

    relay
        .ps
        .handle_iwant(new_lazy.id(), topic, vec![msg_id])
        .await
        .expect("iwant handled");
    assert!(relay
        .frames_to(new_lazy.id())
        .iter()
        .any(|frame| sgss(frame) && contains(frame, &envelope)));

    let unsigned_raw: Bytes = postcard::to_stdvec(&GossipMessage {
        header: single_sig::synthetic_header(topic, &envelope, now_secs()),
        payload: Some(envelope.clone()),
        signature: Vec::new(),
        public_key: Vec::new(),
    })
    .expect("raw")
    .into();
    assert!(relay
        .ps
        .transport
        .send_to_peer(old_eager.id(), GossipStreamType::PubSub, unsigned_raw)
        .await
        .is_err());
    assert!(relay.frames_to(old_eager.id()).is_empty());
}

#[tokio::test]
async fn legacy_and_default_off_nodes_interoperate_both_ways_with_flag_on_node() {
    let topic = TopicId::new([0x64; 32]);
    let on = Node::new(true);
    let off = Node::new(false);
    let legacy = Node::legacy();
    pair(&on, &off).await;
    pair(&on, &legacy).await;
    let origin_key = test_signing_key();
    register(&[&on], topic, &EnvelopeValidator::new(&[&origin_key]));

    for bit in 0..5 {
        assert!(
            on.ps.peer_supports_cap(off.id(), 1 << bit),
            "bit {bit} lost against a peer that does not know CAP_SINGLE_SIG_V1"
        );
    }
    assert!(!on
        .ps
        .peer_supports_cap(off.id(), key_cache::CAP_SINGLE_SIG_V1));
    assert!(!on
        .ps
        .peer_supports_cap(legacy.id(), key_cache::CAP_WIRE_PRUNE_GRAFT));

    on.set_peers(topic, &[off.id()], &[]).await;
    off.set_peers(topic, &[on.id()], &[]).await;
    legacy.set_peers(topic, &[on.id()], &[]).await;
    let mut off_rx = off.ps.subscribe_ready(topic).await;
    let mut legacy_rx = legacy.ps.subscribe_ready(topic).await;

    let to_off_payload = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"on->off",
    );
    on.ps
        .publish_local(topic, to_off_payload.clone())
        .await
        .expect("publish");
    let frame = on.frames_to(off.id()).pop().expect("frame to off");
    assert!(!sgss(&frame));
    off.receive_from(&on, frame).await.expect("off accepts");
    assert_eq!(off_rx.try_recv().expect("off delivered").1, to_off_payload);

    on.ps
        .set_content_bound_msg_id_policy(ContentBoundMsgIdPolicy::AcceptOnly);
    on.set_peers(topic, &[legacy.id()], &[]).await;
    on.ps
        .publish_local(topic, Bytes::from_static(b"on->legacy"))
        .await
        .expect("publish");
    let frame = on.frames_to(legacy.id()).pop().expect("frame to legacy");
    assert!(!sgss(&frame));
    legacy
        .receive_from(&on, frame)
        .await
        .expect("legacy accepts");
    assert_eq!(
        &legacy_rx.try_recv().expect("legacy delivered").1[..],
        b"on->legacy"
    );

    let mut on_rx = on.ps.subscribe_ready(topic).await;
    off.ps
        .publish_local(topic, Bytes::from_static(b"off->on"))
        .await
        .expect("publish");
    on.receive_from(&off, off.frames_to(on.id()).pop().expect("frame"))
        .await
        .expect("on accepts");
    assert_eq!(&on_rx.try_recv().expect("on delivered").1[..], b"off->on");

    legacy
        .ps
        .publish_local(topic, Bytes::from_static(b"legacy->on"))
        .await
        .expect("publish");
    on.receive_from(&legacy, legacy.frames_to(on.id()).pop().expect("frame"))
        .await
        .expect("on accepts");
    assert_eq!(
        &on_rx.try_recv().expect("on delivered").1[..],
        b"legacy->on"
    );
    assert_eq!(on.ps.single_signature_stats().frames_sent, 0);
}

async fn dedupe_case(signed_first: bool) {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x65; 32]);
    let receiver = Node::new(true);
    let sgss_sender = Node::new(true);
    let signed_sender = Node::new(false);
    pair(&receiver, &sgss_sender).await;
    pair(&receiver, &signed_sender).await;
    register(&[&receiver], topic, &validator);
    let mut rx = receiver.ps.subscribe_ready(topic).await;
    let envelope = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"dedupe",
    );
    let unsigned = single_sig::encode(&topic, &envelope).expect("encode");
    let signed = signed_v3_raw(&signed_sender.ps.signing_key, topic, &envelope);
    if signed_first {
        receiver
            .receive_from(&signed_sender, signed)
            .await
            .expect("signed");
        receiver
            .receive_from(&sgss_sender, unsigned)
            .await
            .expect("unsigned dup");
        assert_eq!(
            validator.calls(),
            0,
            "duplicate must not spend inner verification"
        );
    } else {
        receiver
            .receive_from(&sgss_sender, unsigned)
            .await
            .expect("unsigned");
        receiver
            .receive_from(&signed_sender, signed)
            .await
            .expect("signed dup");
        assert_eq!(validator.calls(), 1);
    }
    assert_eq!(rx.try_recv().expect("delivered once").1, envelope);
    assert!(rx.try_recv().is_err(), "delivered twice");
}

#[tokio::test]
async fn signed_then_unsigned_copy_is_delivered_once() {
    dedupe_case(true).await;
}

#[tokio::test]
async fn unsigned_then_signed_copy_is_delivered_once() {
    dedupe_case(false).await;
}

#[tokio::test]
async fn kill_switch_reverts_egress_to_signed_immediately_and_keeps_ingress() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x66; 32]);
    let a = Node::new(true);
    let b = Node::new(true);
    let c = Node::new(true);
    pair(&a, &b).await;
    pair(&b, &c).await;
    register(&[&a, &b, &c], topic, &validator);
    a.set_peers(topic, &[b.id()], &[]).await;
    b.set_peers(topic, &[c.id()], &[]).await;

    let first = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"first",
    );
    a.ps.publish_local(topic, first).await.expect("publish");
    assert!(sgss(&a.frames_to(b.id())[0]));

    a.ps.set_single_signature_egress_killed(true);
    let second = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"second",
    );
    a.ps.publish_local(topic, second.clone())
        .await
        .expect("publish");
    let frames = a.frames_to(b.id());
    assert_eq!(frames.len(), 2);
    assert!(!sgss(&frames[1]), "killed egress still emitted SGSS");
    let mut b_rx = b.ps.subscribe_ready(topic).await;
    b.receive_from(&a, frames[1].clone())
        .await
        .expect("signed accepted");
    assert_eq!(b_rx.try_recv().expect("delivered").1, second);

    b.ps.set_single_signature_egress_killed(true);
    let third = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"third",
    );
    b.receive_from(&a, single_sig::encode(&topic, &third).expect("encode"))
        .await
        .expect("killed node still accepts SGSS");
    assert_eq!(b_rx.try_recv().expect("delivered").1, third);
    assert!(
        b.frames_to(c.id())
            .iter()
            .all(|frame| !contains(frame, &third)),
        "killed relay forwarded an unsigned-only copy"
    );
}

#[tokio::test]
async fn negotiated_eager_frame_carries_at_most_3600_crypto_bytes() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x67; 32]);
    let a = Node::new(true);
    let b = Node::new(true);
    let old = Node::new(false);
    pair(&a, &b).await;
    pair(&a, &old).await;
    register(&[&a, &b], topic, &validator);
    a.set_peers(topic, &[b.id(), old.id()], &[]).await;
    let body = vec![0x42; 600];
    let envelope = seal(&origin_key, origin_key.peer_id(), topic, now_secs(), &body);
    a.ps.publish_local(topic, envelope.clone())
        .await
        .expect("publish");
    let to_b = a.frames_to(b.id()).pop().expect("frame");
    assert!(sgss(&to_b));
    let sgss_overhead = to_b.len() - envelope.len();
    assert_eq!(sgss_overhead, 6 + 32 + 2);
    let crypto_bytes = to_b.len() - sgss_overhead - ENVELOPE_FIXED_NON_CRYPTO - body.len();
    assert_eq!(crypto_bytes, ML_DSA_65_SIGNATURE_BYTES + ENVELOPE_KEY_REF);
    assert!(crypto_bytes <= 3_600, "crypto bytes {crypto_bytes}");
    let to_old = a.frames_to(old.id()).pop().expect("frame");
    assert!(to_old.len() >= to_b.len() + ML_DSA_65_SIGNATURE_BYTES);
    assert_eq!(a.ps.single_signature_stats().frames_sent, 1);
}

#[tokio::test]
async fn flag_toggle_only_changes_advertised_bit_and_respects_disabled_wave2() {
    let node = Node::new(false);
    let caps = || node.ps.key_cache.lock().expect("kc").local_caps();
    assert_eq!(caps(), key_cache::LOCAL_WAVE2_CAPS);
    node.ps.set_single_signature_enabled(true);
    assert_eq!(
        caps(),
        key_cache::LOCAL_WAVE2_CAPS | key_cache::CAP_SINGLE_SIG_V1
    );
    node.ps.set_wave2_capabilities_enabled(false);
    assert_eq!(caps(), 0);
    node.ps.set_single_signature_enabled(true);
    assert_eq!(
        caps(),
        0,
        "must not start advertising on a legacy-mode node"
    );
    node.ps.set_wave2_capabilities_enabled(true);
    assert_eq!(
        caps(),
        key_cache::LOCAL_WAVE2_CAPS | key_cache::CAP_SINGLE_SIG_V1
    );
    node.ps.set_single_signature_enabled(false);
    assert_eq!(caps(), key_cache::LOCAL_WAVE2_CAPS);
}

fn agent_key_ref(key: &MlDsaKeyPair) -> KeyRef {
    KeyRef::from_public_key(KeyDomain::AgentSha256, key.public_key())
}

fn agent_signed_bytes(topic: TopicId, agent_id: &[u8; 32], ts: u64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"test-x0xv4a");
    out.extend_from_slice(&topic.to_bytes());
    out.extend_from_slice(agent_id);
    out.extend_from_slice(&ts.to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn seal_agent(
    key: &MlDsaKeyPair,
    claimed_agent_id: [u8; 32],
    topic: TopicId,
    ts: u64,
    body: &[u8],
) -> Bytes {
    let signature = key
        .sign(&agent_signed_bytes(topic, &claimed_agent_id, ts, body))
        .expect("inner agent sign");
    assert_eq!(signature.len(), ML_DSA_65_SIGNATURE_BYTES);
    let mut out = Vec::new();
    out.extend_from_slice(AGENT_ENVELOPE_MAGIC);
    out.extend_from_slice(&claimed_agent_id);
    out.extend_from_slice(&ts.to_le_bytes());
    out.extend_from_slice(&u32::try_from(body.len()).expect("len").to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&signature);
    out.into()
}

struct AgentDomainValidator {
    expected_topic: TopicId,
    keys: KeyCacheHandle,
    calls: AtomicUsize,
}

impl AgentDomainValidator {
    fn new(expected_topic: TopicId, keys: KeyCacheHandle) -> Arc<Self> {
        Arc::new(Self {
            expected_topic,
            keys,
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl InnerSignatureValidator for AgentDomainValidator {
    fn verify(&self, topic: &TopicId, payload: &[u8]) -> InnerVerdict {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let Some(rest) = payload.strip_prefix(AGENT_ENVELOPE_MAGIC) else {
            return InnerVerdict::Invalid;
        };
        let Some((claimed, rest)) = rest.split_at_checked(32) else {
            return InnerVerdict::Invalid;
        };
        let Ok(claimed): std::result::Result<[u8; 32], _> = claimed.try_into() else {
            return InnerVerdict::Invalid;
        };
        let Some((ts_bytes, rest)) = rest.split_at_checked(8) else {
            return InnerVerdict::Invalid;
        };
        let Ok(ts_arr) = ts_bytes.try_into() else {
            return InnerVerdict::Invalid;
        };
        let ts = u64::from_le_bytes(ts_arr);
        let Some((len_bytes, rest)) = rest.split_at_checked(4) else {
            return InnerVerdict::Invalid;
        };
        let Ok(len_arr) = len_bytes.try_into() else {
            return InnerVerdict::Invalid;
        };
        let Ok(len) = usize::try_from(u32::from_le_bytes(len_arr)) else {
            return InnerVerdict::Invalid;
        };
        let Some((body, signature)) = rest.split_at_checked(len) else {
            return InnerVerdict::Invalid;
        };
        // Pre-park check order: exact framing -> topic binding -> [-300 s, +60 s] freshness.
        if signature.len() != ML_DSA_65_SIGNATURE_BYTES
            || *topic != self.expected_topic
            || !single_sig::is_timestamp_fresh(ts, now_secs())
        {
            return InnerVerdict::Invalid;
        }
        let key_ref = KeyRef::agent_sha256(claimed);
        let Some(public_key) = self.keys.lookup(key_ref) else {
            return InnerVerdict::UnknownKey(key_ref);
        };
        match MlDsaKeyPair::verify(
            &public_key,
            &agent_signed_bytes(*topic, &claimed, ts, body),
            signature,
        ) {
            Ok(true) => InnerVerdict::Valid { origin: claimed },
            _ => InnerVerdict::Invalid,
        }
    }
}

fn test_now() -> Instant {
    TopicState::new().last_activity
}

async fn flush_key_controls(node: &Node) {
    PlumtreePubSub::<RecordingTransport>::flush_key_cache_controls(
        &node.ps.key_cache,
        &node.ps.transport,
        &node.ps.signing_key,
        &node.ps.egress_limiter,
        &node.ps.stage_stats,
        &node.ps.wave2_stats,
        test_now,
    )
    .await;
}

#[tokio::test]
async fn cross_domain_key_cache_never_collides_between_transport_and_agent_sha256() {
    let node = Node::new(true);
    let dual_key = test_signing_key();
    let transport_ref = KeyRef::transport_peer_v2(dual_key.peer_id());
    let agent_ref = agent_key_ref(&dual_key);
    assert_ne!(transport_ref.id, agent_ref.id);

    assert!(node
        .ps
        .insert_verified_key(transport_ref, dual_key.public_key().to_vec()));
    assert!(node.ps.lookup_verified_key(transport_ref).is_some());
    assert!(node.ps.lookup_verified_key(agent_ref).is_none());
    assert!(node
        .ps
        .lookup_verified_key(KeyRef::agent_sha256(transport_ref.id))
        .is_none());

    assert!(!node.ps.insert_verified_key(
        KeyRef::agent_sha256(transport_ref.id),
        dual_key.public_key().to_vec()
    ));
    assert!(node
        .ps
        .insert_verified_key(agent_ref, dual_key.public_key().to_vec()));
    assert!(node.ps.lookup_verified_key(agent_ref).is_some());
    assert!(node
        .ps
        .lookup_verified_key(KeyRef::transport_peer_v2(PeerId::new(agent_ref.id)))
        .is_none());
}

#[tokio::test]
async fn unknown_key_parks_fetches_verifies_and_evicts_forged_key_responses() {
    let topic = TopicId::new([0x71; 32]);
    let a = Node::new(true);
    let b = Node::new(true);
    let c = Node::new(true);
    pair(&a, &b).await;
    pair(&b, &c).await;

    let v_a = AgentDomainValidator::new(topic, a.ps.key_cache_handle());
    let v_b = AgentDomainValidator::new(topic, b.ps.key_cache_handle());
    let v_c = AgentDomainValidator::new(topic, c.ps.key_cache_handle());
    a.ps.register_inner_signature_validator(topic, v_a);
    b.ps.register_inner_signature_validator(topic, Arc::clone(&v_b) as Arc<_>);
    c.ps.register_inner_signature_validator(topic, v_c);
    b.set_peers(topic, &[c.id()], &[]).await;
    let mut b_rx = b.ps.subscribe_ready(topic).await;

    let cold_agent = test_signing_key();
    let cold_ref = agent_key_ref(&cold_agent);
    assert!(a
        .ps
        .insert_verified_key(cold_ref, cold_agent.public_key().to_vec()));

    let envelope = seal_agent(&cold_agent, cold_ref.id, topic, now_secs(), b"cold-agent");
    let msg_id = content_id(topic, &envelope);
    let sgss_frame = single_sig::encode(&topic, &envelope).expect("encode sgss");

    // 1. Cold arrival parks without delivering, forwarding, marking seen, or penalizing `a`.
    a.tr.clear_sent();
    b.tr.clear_sent();
    b.receive_from(&a, sgss_frame)
        .await
        .expect("cold key parks cleanly");
    assert_eq!(b.ps.single_signature_stats().frames_parked, 1);
    assert_eq!(b.ps.single_signature_stats().frames_accepted, 0);
    assert_eq!(b.ps.single_signature_stats().frames_invalid, 0);
    assert_eq!(v_b.calls(), 1);
    assert!(b_rx.try_recv().is_err(), "must not deliver before verify");
    assert!(
        !b.has_seen(topic, &msg_id).await,
        "must not mark seen while parked"
    );
    assert_eq!(b.cached_single_sig_only(topic, &msg_id).await, None);
    assert!(
        b.frames_to(c.id()).is_empty(),
        "must not forward while parked"
    );
    assert_eq!(b.invalid_score_for(topic, a.id()), 0.0);

    // 2. `b` emits unsigned DomainRequest to `a`; `a` replies with unsigned DomainResponse.
    flush_key_controls(&b).await;
    let req_frames = b.all_frames_to(a.id());
    assert_eq!(req_frames.len(), 1);
    assert!(
        control_batch::is_control_batch(&req_frames[0]) && req_frames[0].len() < 80,
        "DomainRequest must ride unsigned SGCB (< 80 B), got {} B",
        req_frames[0].len()
    );
    a.receive_from(&b, req_frames[0].clone())
        .await
        .expect("a accepts DomainRequest");

    flush_key_controls(&a).await;
    let resp_frames = a.all_frames_to(b.id());
    assert_eq!(resp_frames.len(), 1);
    assert!(control_batch::is_control_batch(&resp_frames[0]));

    // 3. `b` receives DomainResponse -> verifies once, delivers, marks seen, and forwards to `c`.
    b.receive_from(&a, resp_frames[0].clone())
        .await
        .expect("b replays parked SGSS after DomainResponse");
    assert_eq!(b.ps.single_signature_stats().frames_accepted, 1);
    assert_eq!(b.ps.key_cache_stats().replay_success, 1);
    assert_eq!(b.invalid_score_for(topic, a.id()), 0.0);
    assert!(b.has_seen(topic, &msg_id).await);
    assert_eq!(
        b_rx.try_recv().expect("delivered after key fetch").1,
        envelope
    );
    let forwarded = b.frames_to(c.id());
    assert_eq!(forwarded.len(), 1);
    assert!(sgss(&forwarded[0]));

    // 4. Forged signature under a hash-matching cold key penalizes `a` on replay AND evicts the unverified key.
    let attacker_agent = test_signing_key();
    let attacker_ref = agent_key_ref(&attacker_agent);
    let impostor_signer = test_signing_key();
    assert!(a
        .ps
        .insert_verified_key(attacker_ref, attacker_agent.public_key().to_vec()));
    let forged_env = seal_agent(
        &impostor_signer,
        attacker_ref.id,
        topic,
        now_secs(),
        b"forged-cold",
    );
    let forged_id = content_id(topic, &forged_env);
    a.tr.clear_sent();
    b.tr.clear_sent();
    b.receive_from(&a, single_sig::encode(&topic, &forged_env).expect("encode"))
        .await
        .expect("parks before key arrives");
    flush_key_controls(&b).await;
    for req in b.all_frames_to(a.id()) {
        a.receive_from(&b, req).await.expect("a req");
    }
    flush_key_controls(&a).await;
    for resp in a.all_frames_to(b.id()) {
        b.receive_from(&a, resp).await.expect("b resp");
    }
    assert_eq!(b.ps.single_signature_stats().frames_invalid, 1);
    assert_eq!(b.ps.key_cache_stats().replay_failure, 1);
    assert!(b.invalid_score_for(topic, a.id()) > 0.0);
    assert!(!b.has_seen(topic, &forged_id).await);
    assert!(b_rx.try_recv().is_err());
    assert!(
        b.ps.key_cache_handle().peek(attacker_ref).is_none(),
        "key that failed every replay signature check must be evicted from resolved LRU"
    );
}

#[tokio::test]
async fn unknown_key_timeout_drops_without_peer_penalty_and_releases_id() {
    let topic = TopicId::new([0x72; 32]);
    let silent_relay = Node::new(true);
    let honest_relay = Node::new(true);
    let receiver = Node::new(true);
    pair(&silent_relay, &receiver).await;
    pair(&honest_relay, &receiver).await;

    let validator = AgentDomainValidator::new(topic, receiver.ps.key_cache_handle());
    receiver
        .ps
        .register_inner_signature_validator(topic, validator);
    let mut rx = receiver.ps.subscribe_ready(topic).await;

    let cold_agent = test_signing_key();
    let cold_ref = agent_key_ref(&cold_agent);
    assert!(honest_relay
        .ps
        .insert_verified_key(cold_ref, cold_agent.public_key().to_vec()));

    let envelope = seal_agent(&cold_agent, cold_ref.id, topic, now_secs(), b"timeout-safe");
    let msg_id = content_id(topic, &envelope);
    let sgss_frame = single_sig::encode(&topic, &envelope).expect("encode");

    receiver
        .receive_from(&silent_relay, sgss_frame.clone())
        .await
        .expect("parked");
    assert_eq!(receiver.ps.single_signature_stats().frames_parked, 1);

    // Expire after 5 s PENDING_TTL when `silent_relay` never supplies the key.
    {
        let mut kc = receiver.ps.key_cache.lock().expect("kc");
        kc.expire(test_now() + Duration::from_secs(6));
        assert_eq!(
            kc.session_pending_timeouts(AuthenticatedSession {
                peer: silent_relay.id(),
                generation: 1,
            }),
            1
        );
    }
    assert_eq!(receiver.ps.key_cache_stats().pending_timeouts, 1);
    assert_eq!(
        receiver.invalid_score_for(topic, silent_relay.id()),
        0.0,
        "key fetch timeout must never penalize P4 invalid-message score"
    );
    assert!(!receiver.has_seen(topic, &msg_id).await);

    // `honest_relay` can now deliver and supply the key for the exact same `msg_id`.
    receiver.tr.clear_sent();
    honest_relay.tr.clear_sent();
    receiver
        .receive_from(&honest_relay, sgss_frame)
        .await
        .expect("parked from honest relay");
    flush_key_controls(&receiver).await;
    for req in receiver.all_frames_to(honest_relay.id()) {
        honest_relay
            .receive_from(&receiver, req)
            .await
            .expect("req");
    }
    flush_key_controls(&honest_relay).await;
    for resp in honest_relay.all_frames_to(receiver.id()) {
        receiver
            .receive_from(&honest_relay, resp)
            .await
            .expect("resp");
    }
    assert_eq!(
        rx.try_recv().expect("delivered from honest relay").1,
        envelope
    );
}

#[tokio::test]
async fn freshness_bounds_enforce_minus_300s_to_plus_60s_before_unknown_key_parking() {
    let now = 1_000_000u64;
    assert!(!single_sig::is_timestamp_fresh(now - 301, now));
    assert!(single_sig::is_timestamp_fresh(now - 300, now));
    assert!(single_sig::is_timestamp_fresh(now, now));
    assert!(single_sig::is_timestamp_fresh(now + 60, now));
    assert!(!single_sig::is_timestamp_fresh(now + 61, now));
    assert!(!single_sig::is_timestamp_fresh(0, u64::MAX));
    assert!(!single_sig::is_timestamp_fresh(u64::MAX, 0));

    let topic = TopicId::new([0x73; 32]);
    let wrong_topic = TopicId::new([0x74; 32]);
    let a = Node::new(true);
    let b = Node::new(true);
    pair(&a, &b).await;
    let validator = AgentDomainValidator::new(topic, b.ps.key_cache_handle());
    b.ps.register_inner_signature_validator(topic, Arc::clone(&validator) as Arc<_>);
    b.ps.register_inner_signature_validator(wrong_topic, Arc::clone(&validator) as Arc<_>);

    let cold_agent = test_signing_key();
    let cold_ref = agent_key_ref(&cold_agent);

    // Exact 1 s edges are proven above on pure `is_timestamp_fresh`; use multi-second margins
    // against live `SystemTime` here so ML-DSA signing across second ticks is never flaky.
    let bad_framing = single_sig::encode(&topic, b"not-an-envelope").expect("encode");
    let bad_topic_env = seal_agent(&cold_agent, cold_ref.id, topic, now_secs(), b"wrong-topic");
    let bad_topic = single_sig::encode(&wrong_topic, &bad_topic_env).expect("encode");
    let too_old = single_sig::encode(
        &topic,
        &seal_agent(
            &cold_agent,
            cold_ref.id,
            topic,
            now_secs() - 315,
            b"too-old",
        ),
    )
    .expect("encode");
    let too_future = single_sig::encode(
        &topic,
        &seal_agent(
            &cold_agent,
            cold_ref.id,
            topic,
            now_secs() + 75,
            b"too-future",
        ),
    )
    .expect("encode");

    for rejected in [bad_framing, bad_topic, too_old, too_future] {
        assert!(b.receive_from(&a, rejected).await.is_err());
    }
    assert_eq!(
        b.ps.single_signature_stats().frames_parked,
        0,
        "pre-park framing/topic/freshness failures must never park in KeyCache"
    );
    assert_eq!(b.ps.single_signature_stats().frames_invalid, 4);

    let within_past = seal_agent(
        &cold_agent,
        cold_ref.id,
        topic,
        now_secs() - 285,
        b"past-ok",
    );
    b.receive_from(
        &a,
        single_sig::encode(&topic, &within_past).expect("encode"),
    )
    .await
    .expect("past window accepted into UnknownKey park");
    let within_future = seal_agent(
        &cold_agent,
        cold_ref.id,
        topic,
        now_secs() + 45,
        b"future-ok",
    );
    b.receive_from(
        &a,
        single_sig::encode(&topic, &within_future).expect("encode"),
    )
    .await
    .expect("future skew window accepted into UnknownKey park");
    assert_eq!(b.ps.single_signature_stats().frames_parked, 2);
}

#[tokio::test]
async fn seen_set_ttl_is_420s_blocking_replays_past_360s_validity_window() {
    assert_eq!(super::V3_SEEN_TTL_SECS, 420);
    let mesh = three_node_mesh().await;
    let mut rx = mesh.b.ps.subscribe_ready(mesh.topic).await;
    let envelope = seal(
        &mesh.origin_key,
        mesh.origin_key.peer_id(),
        mesh.topic,
        now_secs(),
        b"420s-seen-ttl",
    );
    let msg_id = content_id(mesh.topic, &envelope);
    let frame = single_sig::encode(&mesh.topic, &envelope).expect("encode");

    mesh.b
        .receive_from(&mesh.a, frame.clone())
        .await
        .expect("initial SGSS accepted");
    assert_eq!(rx.try_recv().expect("delivered").1, envelope);
    assert_eq!(mesh.validator.calls(), 1);

    // Clear 60 s payload caches so 420 s `v3_seen_ids` is the sole replay barrier.
    {
        let mut guard = mesh.b.ps.topics.write_topic(&mesh.topic).await;
        let state = guard.get_mut(&mesh.topic).expect("topic state");
        state.message_cache.lru.clear();
        state.replay_cache.clear();
        let base = test_now();
        state.record_v3_seen_id(msg_id, false, base);
        assert!(state.has_live_v3_seen_id_at(&msg_id, base + Duration::from_secs(360)));
        assert!(state.has_live_v3_seen_id_at(&msg_id, base + Duration::from_secs(419)));
        assert!(!state.has_live_v3_seen_id_at(&msg_id, base + Duration::from_secs(420)));

        // Backdate to 360 s ago (where the old 360 s TTL would have expired!) -> MUST still suppress.
        state.record_v3_seen_id(msg_id, false, test_now() - Duration::from_secs(360));
    }
    mesh.b
        .receive_from(&mesh.a, frame.clone())
        .await
        .expect("360 s duplicate still suppressed");
    assert_eq!(
        mesh.validator.calls(),
        1,
        "420 s seen-set must suppress duplicate at 360 s without re-verifying"
    );
    assert!(rx.try_recv().is_err());

    // Backdate to 418 s ago -> still suppressed.
    {
        let mut guard = mesh.b.ps.topics.write_topic(&mesh.topic).await;
        guard
            .get_mut(&mesh.topic)
            .expect("topic state")
            .record_v3_seen_id(msg_id, false, test_now() - Duration::from_secs(418));
    }
    mesh.b
        .receive_from(&mesh.a, frame.clone())
        .await
        .expect("418 s duplicate still suppressed");
    assert_eq!(mesh.validator.calls(), 1);
    assert!(rx.try_recv().is_err());

    // Backdate to 421 s ago -> expired past 420 s TTL, re-enters validator.
    {
        let mut guard = mesh.b.ps.topics.write_topic(&mesh.topic).await;
        guard
            .get_mut(&mesh.topic)
            .expect("topic state")
            .record_v3_seen_id(msg_id, false, test_now() - Duration::from_secs(421));
    }
    mesh.b
        .receive_from(&mesh.a, frame)
        .await
        .expect("expired past 420 s re-verifies");
    assert_eq!(mesh.validator.calls(), 2);
}

#[tokio::test]
async fn mixed_mesh_late_signed_v3_duplicate_upgrades_cached_message_once_and_rate_limits() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x75; 32]);

    let sgss_origin = Node::new(true);
    let relay = Node::new(true);
    let signed_dup_peer = Node::new(false);
    let attacker_peer = Node::new(false);
    let non_sgss_consumer = Node::new(false);

    for peer in [
        &sgss_origin,
        &signed_dup_peer,
        &attacker_peer,
        &non_sgss_consumer,
    ] {
        pair(&relay, peer).await;
    }
    register(&[&sgss_origin, &relay], topic, &validator);
    relay.set_peers(topic, &[], &[non_sgss_consumer.id()]).await;
    let mut relay_rx = relay.ps.subscribe_ready(topic).await;
    let mut consumer_rx = non_sgss_consumer.ps.subscribe_ready(topic).await;

    let envelope = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"mixed-mesh-upgrade",
    );
    let msg_id = content_id(topic, &envelope);
    let sgss_frame = single_sig::encode(&topic, &envelope).expect("encode sgss");

    // 1. SGSS copy arrives first: cached as `single_sig_only`, unservable to `non_sgss_consumer`.
    relay
        .receive_from(&sgss_origin, sgss_frame)
        .await
        .expect("relay accepts SGSS");
    assert_eq!(
        relay_rx.try_recv().expect("relay delivered once").1,
        envelope
    );
    assert_eq!(
        relay.cached_single_sig_only(topic, &msg_id).await,
        Some(true)
    );
    relay
        .ps
        .handle_iwant(non_sgss_consumer.id(), topic, vec![msg_id])
        .await
        .expect("iwant before upgrade");
    assert!(
        relay.frames_to(non_sgss_consumer.id()).is_empty(),
        "unsigned-only entry must not be served to non-SGSS peer"
    );

    // 2. Forged outer signature on duplicate MUST fail verification, penalize attacker, and leave cache un-upgraded.
    let mut forged_dup: GossipMessage = postcard::from_bytes(&signed_v3_raw(
        &attacker_peer.ps.signing_key,
        topic,
        &envelope,
    ))
    .expect("decode");
    forged_dup.signature[0] ^= 0xff;
    let forged_dup_wire: Bytes = postcard::to_stdvec(&forged_dup).expect("encode").into();
    assert!(relay
        .receive_from(&attacker_peer, forged_dup_wire)
        .await
        .is_err());
    assert!(relay.invalid_score_for(topic, attacker_peer.id()) > 0.0);
    assert_eq!(
        relay.cached_single_sig_only(topic, &msg_id).await,
        Some(true),
        "forged outer sig must not clear single_sig_only"
    );
    assert_eq!(relay.ps.single_signature_stats().frames_upgraded, 0);

    // 3. Genuine signed v3 duplicate verifies outer sig ONCE, attaches origin_auth, and clears single_sig_only.
    let outer_verifies_before = relay
        .ps
        .verify_by_kind_stats()
        .for_kind(MessageKind::Eager)
        .attempts;
    let signed_dup = signed_v3_raw(&signed_dup_peer.ps.signing_key, topic, &envelope);
    relay
        .receive_from(&signed_dup_peer, signed_dup.clone())
        .await
        .expect("genuine signed duplicate accepted");
    assert_eq!(
        relay
            .ps
            .verify_by_kind_stats()
            .for_kind(MessageKind::Eager)
            .attempts,
        outer_verifies_before + 1
    );
    assert_eq!(
        relay.cached_single_sig_only(topic, &msg_id).await,
        Some(false)
    );
    assert_eq!(relay.ps.single_signature_stats().frames_upgraded, 1);
    assert!(
        relay_rx.try_recv().is_err(),
        "upgrade must never re-deliver to local subscribers"
    );

    // 4. Subsequent signed duplicate of the SAME msg_id spends ZERO outer ML-DSA verifications ("once per ID").
    relay
        .receive_from(&signed_dup_peer, signed_dup)
        .await
        .expect("third duplicate ignored pre-verify");
    assert_eq!(
        relay
            .ps
            .verify_by_kind_stats()
            .for_kind(MessageKind::Eager)
            .attempts,
        outer_verifies_before + 1,
        "already-upgraded cached message must not verify outer sig a second time"
    );
    assert_eq!(relay.ps.single_signature_stats().frames_upgraded, 1);

    // 5. `non_sgss_consumer` now pulls via IWANT and receives a valid signed v3 frame whose signature verifies!
    relay
        .ps
        .handle_iwant(non_sgss_consumer.id(), topic, vec![msg_id])
        .await
        .expect("iwant after upgrade");
    let served = relay.frames_to(non_sgss_consumer.id());
    assert_eq!(served.len(), 1);
    assert!(!sgss(&served[0]));
    non_sgss_consumer
        .receive_from(&relay, served[0].clone())
        .await
        .expect("non-SGSS consumer verifies upgraded outer signature");
    assert_eq!(
        consumer_rx
            .try_recv()
            .expect("delivered to non-SGSS consumer")
            .1,
        envelope
    );

    // 6. Per-peer rate limit caps outer-sig upgrade verifications under duplicate burst floods.
    let flood_peer = Node::new(false);
    pair(&relay, &flood_peer).await;
    let mut flood_dups = Vec::new();
    for idx in 0u32..40 {
        let env = seal(
            &origin_key,
            origin_key.peer_id(),
            topic,
            now_secs(),
            &idx.to_le_bytes(),
        );
        relay
            .receive_from(
                &sgss_origin,
                single_sig::encode(&topic, &env).expect("encode"),
            )
            .await
            .expect("sgss flood seed");
        flood_dups.push(signed_v3_raw(&flood_peer.ps.signing_key, topic, &env));
    }
    let attempts_before_flood = relay
        .ps
        .verify_by_kind_stats()
        .for_kind(MessageKind::Eager)
        .attempts;
    let flood_started = test_now();
    for dup in flood_dups {
        relay
            .ps
            .handle_authenticated_message(
                AuthenticatedSession {
                    peer: flood_peer.id(),
                    generation: 1,
                },
                dup,
            )
            .await
            .expect("flood duplicate handled");
    }
    let max_with_refill = (super::SIG_UPGRADE_BURST
        + (flood_started.elapsed().as_secs_f64() * super::SIG_UPGRADE_REFILL_PER_SEC).ceil())
        as u64;
    let flood_attempts = relay
        .ps
        .verify_by_kind_stats()
        .for_kind(MessageKind::Eager)
        .attempts
        - attempts_before_flood;
    assert!(
        flood_attempts >= super::SIG_UPGRADE_BURST as u64
            && flood_attempts <= max_with_refill
            && flood_attempts < 40,
        "per-peer upgrade token bucket must cap outer ML-DSA verifications (attempts={flood_attempts}, max_with_refill={max_with_refill})"
    );
}

#[tokio::test]
async fn mixed_mesh_upgrade_probes_session_peers_without_deadlock_and_rearms_ihave() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x76; 32]);

    // Case A (B1 regression): all topic mesh peers are SGSS-capable, plus a 3rd SGSS session.
    // Signed v3 duplicate must walk `key_cache.sessions()` without self-deadlocking `key_cache`,
    // see zero non-SGSS peers, and spend 0 outer ML-DSA verifications.
    let pure_relay = Node::new(true);
    let sgss_a = Node::new(true);
    let sgss_b = Node::new(true);
    let sgss_c = Node::new(true);
    for peer in [&sgss_a, &sgss_b, &sgss_c] {
        pair(&pure_relay, peer).await;
    }
    register(&[&pure_relay, &sgss_a, &sgss_b, &sgss_c], topic, &validator);
    pure_relay.set_peers(topic, &[sgss_c.id()], &[]).await;

    let env_a = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"pure-sgss",
    );
    let id_a = content_id(topic, &env_a);
    pure_relay
        .receive_from(&sgss_a, single_sig::encode(&topic, &env_a).expect("encode"))
        .await
        .expect("accept sgss");
    let verifies_before = pure_relay
        .ps
        .verify_by_kind_stats()
        .for_kind(MessageKind::Eager)
        .attempts;
    let signed_from_b = signed_v3_raw(&sgss_b.ps.signing_key, topic, &env_a);
    tokio::time::timeout(
        Duration::from_secs(2),
        pure_relay.receive_from(&sgss_b, signed_from_b),
    )
    .await
    .expect("must not deadlock on key_cache mutex")
    .expect("duplicate accepted");
    assert_eq!(
        pure_relay
            .ps
            .verify_by_kind_stats()
            .for_kind(MessageKind::Eager)
            .attempts,
        verifies_before,
        "uniform SGSS mesh must spend zero outer verifications on signed duplicates"
    );
    assert_eq!(
        pure_relay.cached_single_sig_only(topic, &id_a).await,
        Some(true)
    );

    // Case B (B1 regression + unjoined session): topic mesh has ONLY SGSS peer `sgss_c`,
    // while `unjoined_v3` is in `key_cache.sessions()` (not in eager_peers or lazy_peers).
    // Signed v3 duplicate must walk `key_cache.sessions()` without deadlock, upgrade cache,
    // and let `unjoined_v3` pull via IWANT.
    let unjoined_v3 = Node::new(false);
    pair(&pure_relay, &unjoined_v3).await;
    let mut unjoined_rx = unjoined_v3.ps.subscribe_ready(topic).await;
    let env_b = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"unjoined-session-upgrade",
    );
    let id_b = content_id(topic, &env_b);
    pure_relay
        .receive_from(&sgss_a, single_sig::encode(&topic, &env_b).expect("encode"))
        .await
        .expect("accept sgss b");
    assert_eq!(
        pure_relay.cached_single_sig_only(topic, &id_b).await,
        Some(true)
    );
    let signed_b = signed_v3_raw(&sgss_b.ps.signing_key, topic, &env_b);
    tokio::time::timeout(
        Duration::from_secs(2),
        pure_relay.receive_from(&sgss_b, signed_b),
    )
    .await
    .expect("must not deadlock when non-SGSS peer is only in key_cache.sessions()")
    .expect("upgrade duplicate accepted");
    assert_eq!(
        pure_relay.cached_single_sig_only(topic, &id_b).await,
        Some(false)
    );
    pure_relay
        .ps
        .handle_iwant(unjoined_v3.id(), topic, vec![id_b])
        .await
        .expect("iwant from unjoined v3 peer");
    let served = pure_relay.frames_to(unjoined_v3.id());
    assert_eq!(served.len(), 1);
    unjoined_v3
        .receive_from(&pure_relay, served[0].clone())
        .await
        .expect("unjoined v3 peer verifies upgraded frame");
    assert_eq!(unjoined_rx.try_recv().expect("delivered").1, env_b);

    // Case C: IHAVE flush ran BEFORE upgrade (marking `msg_id` handed off / skipped for non-SGSS
    // lazy & eager peers); late signed v3 upgrade clears `ihave_advertised` and re-arms IHAVE!
    let relay2 = Node::new(true);
    let old_eager = Node::new(false);
    let old_lazy = Node::new(false);
    for peer in [&sgss_a, &sgss_b, &old_eager, &old_lazy] {
        pair(&relay2, peer).await;
    }
    register(&[&relay2], topic, &validator);
    relay2
        .set_peers(topic, &[old_eager.id()], &[old_lazy.id()])
        .await;
    let env_c = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"rearm-ihave-after-upgrade",
    );
    let id_c = content_id(topic, &env_c);
    relay2
        .receive_from(&sgss_a, single_sig::encode(&topic, &env_c).expect("encode"))
        .await
        .expect("accept sgss c");
    relay2.ps.drive_wave2_flush_at(test_now(), true, 0).await;
    settle().await;
    for old in [&old_eager, &old_lazy] {
        assert!(
            relay2
                .all_frames_to(old.id())
                .iter()
                .all(|frame| !offers(frame, &id_c, &env_c)),
            "must not offer unservable SGSS id before upgrade"
        );
    }
    relay2.tr.clear_sent();
    relay2
        .receive_from(
            &sgss_b,
            signed_v3_raw(&sgss_b.ps.signing_key, topic, &env_c),
        )
        .await
        .expect("upgrade c");
    relay2.ps.drive_wave2_flush_at(test_now(), true, 0).await;
    settle().await;
    for old in [&old_eager, &old_lazy] {
        assert!(
            relay2
                .all_frames_to(old.id())
                .iter()
                .any(|frame| offers(frame, &id_c, &env_c)),
            "upgraded entry must re-arm IHAVE advertisement to previously skipped non-SGSS peers"
        );
    }
}

#[tokio::test]
async fn target_only_v3_frame_bypasses_single_sig_and_preserves_single_hop_ttl() {
    let origin_key = test_signing_key();
    let validator = EnvelopeValidator::new(&[&origin_key]);
    let topic = TopicId::new([0x68; 32]);
    let a = Node::new(true);
    let b = Node::new(true);
    let c = Node::new(true);
    pair(&a, &b).await;
    pair(&b, &c).await;
    register(&[&a, &b, &c], topic, &validator);
    a.set_peers(topic, &[b.id()], &[]).await;
    b.set_peers(topic, &[c.id()], &[]).await;
    let mut sub_b = b.ps.subscribe_ready(topic).await;

    // Positive control: a normal v3 publish (ttl = 10) on this single-sig
    // eligible topic DOES emit a single-sig frame.
    let normal_env = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs(),
        b"normal-mesh-v3",
    );
    a.ps.publish_local(topic, normal_env)
        .await
        .expect("normal publish");
    let normal_frame = a.frames_to(b.id()).pop().expect("normal frame to B");
    assert!(
        sgss(&normal_frame),
        "positive control: normal v3 ttl=10 frame must use single-sig"
    );

    // Target-only v3 publish (ttl = 1): `single_sig_frame_for` must return
    // None so the authenticated `MessageHeader { ttl: 1 }` is preserved intact
    // on the wire instead of being replaced by `SYNTHETIC_TTL = 10`.
    let target_env = seal(
        &origin_key,
        origin_key.peer_id(),
        topic,
        now_secs().saturating_add(1),
        b"target-only-v3-ttl1",
    );
    let before_to_b = a.frames_to(b.id()).len();
    let outcome =
        a.ps.publish_to_peer_only(topic, target_env.clone(), b.id(), Duration::from_secs(1))
            .await
            .expect("target-only v3 publish");
    assert_eq!(outcome, TargetedPublishOutcome::Sent);
    let all_to_b = a.frames_to(b.id());
    assert_eq!(all_to_b.len(), before_to_b + 1);
    let target_frame = all_to_b.last().expect("target-only frame").clone();
    assert!(
        !sgss(&target_frame),
        "ttl <= 1 target-only v3 frame must NEVER be collapsed into a single-sig frame"
    );
    let decoded: GossipMessage = match key_cache::decode(&target_frame) {
        Ok(key_cache::Decoded::Full(m, _)) | Ok(key_cache::Decoded::Ref(m, _)) => m,
        Err(_) => postcard::from_bytes(&target_frame).expect("decode v3 EAGER"),
    };
    assert_eq!(decoded.header.version, 3);
    assert_eq!(decoded.header.ttl, 1);

    // End-to-end proof: delivering the target-only v3 frame to B delivers to
    // B's local subscriber and sends ZERO frames to C.
    let c_frames_before = b.frames_to(c.id()).len();
    b.receive_from(&a, target_frame)
        .await
        .expect("B handles v3 ttl=1 frame");
    let (_, delivered) = sub_b.try_recv().expect("B subscriber receives v3 ttl=1");
    assert_eq!(delivered, target_env);
    assert_eq!(
        b.frames_to(c.id()).len(),
        c_frames_before,
        "B must not forward v3 ttl=1 frame to C"
    );
}
