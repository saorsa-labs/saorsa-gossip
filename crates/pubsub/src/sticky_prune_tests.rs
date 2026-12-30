//! XX-316 P1 #8: a peer's PRUNE survives a transport disconnect.

use super::tests::{test_peer_id, test_signing_key, RecordingTransport};
use super::*;

const PUBLISHES: usize = 20;
const PAYLOAD_BYTES: usize = 1_024;

/// How the sender learns that the refusing peer's connection dropped.
#[derive(Clone, Copy, Debug)]
enum DisconnectPath {
    /// The 1 s transport connectivity refresh.
    ConnectivityRefresh,
    /// The consumer's periodic membership refresh.
    MembershipRefresh,
    /// A send that failed with "peer not connected".
    FailedSend,
}

/// EAGER frames and bytes sent to `peer`.
fn eager_sent_to(transport: &RecordingTransport, peer: PeerId) -> (usize, usize) {
    transport
        .sent_frames()
        .iter()
        .filter(|(to, _, bytes)| {
            *to == peer && peek_message_kind(bytes) == Some(MessageKind::Eager)
        })
        .fold((0, 0), |(frames, total), (_, _, bytes)| {
            (frames + 1, total + bytes.len())
        })
}

async fn publish_burst(pubsub: &PlumtreePubSub<RecordingTransport>, topic: TopicId, tag: u8) {
    for index in 0..PUBLISHES {
        let mut payload = vec![tag; PAYLOAD_BYTES];
        payload[0] = index as u8;
        pubsub
            .publish_local(topic, Bytes::from(payload))
            .await
            .expect("publish");
    }
}

/// `refuser` sends PRUNE, its connection drops and comes back. Returns the
/// EAGER traffic the refuser and an unrefusing peer received afterwards.
async fn eager_after_reconnect(path: DisconnectPath) -> ((usize, usize), (usize, usize)) {
    let local = test_peer_id(1);
    let (healthy, other, refuser) = (test_peer_id(2), test_peer_id(3), test_peer_id(4));
    let all = vec![healthy, other, refuser];
    let transport = RecordingTransport::new(local);
    transport.set_connected_peer_ids(all.clone());
    let pubsub = PlumtreePubSub::new_with_task_control(
        local,
        Arc::clone(&transport),
        test_signing_key(),
        false,
    );
    let topic = TopicId::new([0x88; 32]);
    pubsub.set_topic_peers(topic, all.clone()).await;

    publish_burst(&pubsub, topic, 1).await;
    assert_eq!(eager_sent_to(&transport, refuser).0, PUBLISHES);

    pubsub
        .handle_prune_admitted(refuser, topic)
        .await
        .expect("PRUNE");
    let before = eager_sent_to(&transport, refuser);
    publish_burst(&pubsub, topic, 2).await;
    assert_eq!(
        eager_sent_to(&transport, refuser),
        before,
        "a connected refuser gets no EAGER"
    );

    let remaining = vec![healthy, other];
    transport.set_connected_peer_ids(remaining.clone());
    match path {
        DisconnectPath::ConnectivityRefresh => {
            pubsub.refresh_connected_peers_snapshot_for_test().await;
        }
        DisconnectPath::MembershipRefresh => pubsub.set_topic_peers(topic, remaining).await,
        DisconnectPath::FailedSend => {
            let mut topics = pubsub.topics.write_topic(&topic).await;
            let state = topics.get_mut(&topic).expect("topic");
            let _ = state.evict_not_connected_peer(refuser);
        }
    }
    {
        let topics = pubsub.topics.read_topic(&topic).await;
        let state = topics.get(&topic).expect("topic");
        assert!(!state.eager_peers.contains(&refuser) && !state.lazy_peers.contains(&refuser));
    }

    transport.set_connected_peer_ids(all.clone());
    pubsub.refresh_connected_peers_snapshot_for_test().await;
    pubsub.set_topic_peers(topic, all).await;

    let refuser_before = eager_sent_to(&transport, refuser);
    let healthy_before = eager_sent_to(&transport, healthy);
    publish_burst(&pubsub, topic, 3).await;
    let refuser_after = eager_sent_to(&transport, refuser);
    let healthy_after = eager_sent_to(&transport, healthy);
    let topics = pubsub.topics.read_topic(&topic).await;
    let state = topics.get(&topic).expect("topic");
    assert!(
        state.eager_peers.contains(&refuser) || state.lazy_peers.contains(&refuser),
        "the refuser rejoined the topic"
    );
    (
        (
            refuser_after.0 - refuser_before.0,
            refuser_after.1 - refuser_before.1,
        ),
        (
            healthy_after.0 - healthy_before.0,
            healthy_after.1 - healthy_before.1,
        ),
    )
}

#[tokio::test]
async fn pruned_peer_gets_no_eager_after_reconnect() {
    let mut results = Vec::new();
    for path in [
        DisconnectPath::ConnectivityRefresh,
        DisconnectPath::MembershipRefresh,
        DisconnectPath::FailedSend,
    ] {
        let (refuser, healthy) = eager_after_reconnect(path).await;
        println!("{path:?}: refuser={refuser:?} healthy={healthy:?} (frames, bytes)");
        results.push((path, refuser, healthy));
    }
    for (path, refuser, healthy) in results {
        assert_eq!(healthy.0, PUBLISHES, "{path:?}: healthy peer keeps EAGER");
        assert_eq!(refuser, (0, 0), "{path:?}: refuser must get no EAGER");
    }
}

/// A two-peer topic whose peer `refuser` was pruned at the returned instant.
fn pruned_state(keeper: PeerId, refuser: PeerId) -> (TopicState, Instant) {
    let mut state = TopicState::new();
    let now = state.last_activity;
    state.eager_peers.extend([keeper, refuser]);
    assert!(state.apply_wire_prune_at(refuser, now));
    (state, now)
}

fn disconnect(state: &mut TopicState, peer: PeerId, keeper: PeerId, now: Instant) {
    state.eager_peers.remove(&peer);
    state.lazy_peers.remove(&peer);
    let _ = state.clear_disconnected_peer_cooling(&HashSet::from([keeper]), now);
}

fn reconnect(state: &mut TopicState, peer: PeerId, now: Instant) {
    assert!(state.add_new_peer_lazy(peer, now));
    let _ = state.maintain_degree_at(now);
}

#[test]
fn offline_time_does_not_consume_the_backoff_and_the_peer_recovers() {
    let (keeper, refuser) = (test_peer_id(2), test_peer_id(3));
    let (mut state, pruned_at) = pruned_state(keeper, refuser);

    // 4 s of the 10 s backoff served, then a 60 s outage.
    let dropped_at = pruned_at + Duration::from_secs(4);
    disconnect(&mut state, refuser, keeper, dropped_at);
    let back_at = dropped_at + Duration::from_secs(60);
    reconnect(&mut state, refuser, back_at);
    assert!(state.lazy_peers.contains(&refuser));

    let _ = state.maintain_degree_at(back_at + Duration::from_secs(5));
    assert!(state.lazy_peers.contains(&refuser), "6 s were unserved");
    let _ = state.maintain_degree_at(back_at + Duration::from_secs(6));
    assert!(
        state.eager_peers.contains(&refuser),
        "the peer is eligible again once the backoff is served"
    );
}

#[test]
fn flapping_peer_is_forgotten_at_the_absolute_ttl() {
    let (keeper, refuser) = (test_peer_id(2), test_peer_id(3));
    let (mut state, pruned_at) = pruned_state(keeper, refuser);

    // Every connection drops at once, so the 10 s backoff is never served.
    for cycle in 0..6u32 {
        let at = pruned_at + Duration::from_secs(50) * cycle;
        disconnect(&mut state, refuser, keeper, at);
        let back_at = at + Duration::from_secs(49);
        reconnect(&mut state, refuser, back_at);
        assert!(state.lazy_peers.contains(&refuser), "cycle {cycle}");
        disconnect(&mut state, refuser, keeper, back_at);
    }

    reconnect(&mut state, refuser, pruned_at + PRUNE_MEMORY_TTL);
    assert!(
        state.eager_peers.contains(&refuser),
        "reconnects must not extend the original PRUNE"
    );
}

#[test]
fn liveness_guard_still_overrides_a_resumed_backoff() {
    let (keeper, refuser) = (test_peer_id(2), test_peer_id(3));
    let (mut state, now) = pruned_state(keeper, refuser);
    disconnect(&mut state, refuser, keeper, now);
    state.eager_peers.clear();

    reconnect(&mut state, refuser, now);
    assert!(
        state.eager_peers.contains(&refuser),
        "the only connected peer must carry the topic"
    );
}

#[test]
fn parked_prunes_are_bounded_and_swept() {
    let keeper = test_peer_id(2);
    let mut state = TopicState::new();
    let now = state.last_activity;
    state.eager_peers.insert(keeper);
    let peer = |index: usize| {
        let mut id = [0xAA; 32];
        id[..8].copy_from_slice(&index.to_le_bytes());
        PeerId::new(id)
    };
    for index in 0..MAX_PARKED_PRUNES_PER_TOPIC + 10 {
        let at = now + Duration::from_millis(index as u64);
        state.arm_prune_backoff(peer(index), at);
        state.park_prune_backoff(peer(index), at);
    }
    assert_eq!(state.parked_prunes.len(), MAX_PARKED_PRUNES_PER_TOPIC);
    assert!(
        !state.parked_prunes.contains_key(&peer(0)),
        "oldest evicted"
    );

    state.prune_churned_peer_state(now + PRUNE_MEMORY_TTL + Duration::from_secs(1));
    assert!(state.parked_prunes.is_empty());
}
