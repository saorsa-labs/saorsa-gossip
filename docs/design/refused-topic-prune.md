# Refused-topic PRUNE and sender-side IHAVE suppression (0.7.11)

Status: implemented in `saorsa-gossip-pubsub` 0.7.11. This is a design note, not
an ADR. It records an operational invariant and an additive public API. There is
no wire-format change.

## Problem

PlumTree has no subscription advertisement. x0x seeds each topic's peer set with
every connected peer, so a sender can hold a peer in `eager_peers` for a topic
that peer does not want. Examples are the legacy DM bus `x0x/dm/v1/bus` on
`skip_legacy_dm_bus` nodes, or any unsubscribed topic on a Leaf. Before 0.7.11
the receiver dropped those frames silently and never sent a PRUNE, so the sender
kept pushing EAGER payloads. This was observed at 3-4 Mbps on home uplinks.

## Receiver: `PlumtreePubSub::set_refused_topic_filter`

`RefusedTopicFilter = Arc<dyn Fn(&TopicId) -> bool + Send + Sync>`. A topic is
refused when the predicate returns `true` and the topic is **not** a registered
ADR-013 legacy-compat topic.

The gate runs in `dispatch_message` after priority-hint stripping and before
key-cache decode or miss queuing, ML-DSA verification and `TopicState` creation.
It reads the header with `key_cache::inspect_header`.

| Inbound on a refused topic | Action |
|---|---|
| `EAGER` | Drop. If an authenticated session exists and the peer negotiated `CAP_WIRE_PRUNE_GRAFT`, send one existing wire `PRUNE(topic)`. |
| `IHAVE`, `AntiEntropy`, `PRUNE`, `GRAFT`, `IDONTWANT` (signed or unsigned) | Ignore |
| `IWANT` | Ignore when no `TopicState` exists. Otherwise serve local-origin cached messages only (publish-without-subscribe custody) and never add the requester to the peer sets. |

The PRUNE goes out as an unsigned `HopControlOp::Prune` (~40 B) when the peer
negotiated `CAP_UNSIGNED_CONTROL_V1`. Otherwise it is a signed
`MessageKind::Prune` (~5 KB).

PRUNE rate limiting lives on `PlumtreePubSub` and never touches `TopicState`:

- at most 1 PRUNE per `(topic, peer)` per `DUPLICATE_PRUNE_BACKOFF` (10 s);
- at most 16 per peer per window;
- state is bounded to 1,024 peers × 32 topics, with per-peer tables.

A refused topic has no registered priority, so the PRUNE books as
`TopicPriority::Normal`. The Critical hard-error path cannot be reached from here.

## Effect on unmodified 0.7.10 senders

A 0.7.10 sender already honours the PRUNE through `apply_wire_prune_at`. It
demotes the peer from eager to lazy and sets a 10 s `prune_backoff`, and it never
leaves a multi-peer topic with zero eager peers. It re-grafts the peer only if it
has fewer than 6 eager peers. The refused EAGER stream stops, or drops to about
1 frame per 10-30 s on small senders. Lazy IHAVEs continue at kbps scale.

## Sender: remote-PRUNE IHAVE suppression (local only)

`TopicState::remote_prune_backoff` is set when a wire PRUNE demotes a peer, or
when an existing lazy member sends a repeat PRUNE. While it is active the peer
gets no lazy IHAVE (Wave 2 or signed), no late-offer IHAVE and no anti-entropy
digest for that topic. The peer counts as handed off, so `pending_ihave` still
drains for everyone else. An inbound `GRAFT` or `IWANT` from the peer clears the
backoff at once. Expired or non-member entries are pruned during degree
maintenance and churn cleanup. The rule applies to all topic priorities.

## Unsigned retained / late IHAVE

`retained_announce_work()` and `late_local_offer_keys()` work now goes out as an
unsigned `HopControlOp::IHave` to peers that negotiated
`CAP_UNSIGNED_CONTROL_V1`. Legacy peers and registered topics still get signed
`IHAVE`s. The v3/legacy ID partition is unchanged. 0.7.10 receivers already
accept unsigned IHAVE ops, which need no per-op capability.

## Invariants

- Refusal never prunes other topics and never evicts connections or
  HyParView/SWIM state.
- Refusal never creates `TopicState`, never spends ML-DSA verification and never
  arms GRAFT timers.
- Peers without `CAP_WIRE_PRUNE_GRAFT`, and unauthenticated ingress, get nothing
  new on the wire.

Tests: `crates/pubsub/src/refused_topic_tests.rs`.
