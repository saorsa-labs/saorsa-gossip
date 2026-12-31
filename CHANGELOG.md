# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.16] - 2026-12-31

No wire-format, HTTP or CLI API changes versus `0.7.15`. Adds an additive, opt-in per-topic peer admission Rust API (`TopicPeerFilter`, `PlumtreePubSub::set_topic_peer_filter`, `PlumtreePubSub::reapply_topic_peer_filter`, and four counters on `#[non_exhaustive] Wave2StatsSnapshot`); with no filter installed, behaviour is unchanged. Keeps `ant-quic = "~0.37.3"`.

### Added

- **Per-topic peer admission filter** (#178, x0x #2872): adds `TopicPeerFilter`, `PlumtreePubSub::set_topic_peer_filter`, and `PlumtreePubSub::reapply_topic_peer_filter`, plus four additive `Wave2StatsSnapshot` counters (`peer_filter_inbound_dropped`, `peer_filter_outbound_blocked`, `peer_filter_prune_sent`, `peer_filter_evicted`). When installed, admission is enforced across peer insertion, inbound data and control messages (including pre-key-cache/pre-verify checks and per-op filtering inside unsigned control batches), and every outbound send (including cross-topic batch choke points). A refused peer's `IWANT` receives no reply; a refused `EAGER` gets only a rate-limited Wave 2 wire `PRUNE` (bounded by a dedicated per-peer PRUNE limiter and skipped on registered legacy-compat topics). `reapply_topic_peer_filter` evicts newly refused peers from mesh sets, pending queues, reply claims/probes, and GRAFT timers, and runs degree maintenance to promote replacements. Preserves the `0.7.11` refused-topic guard (`RefusedTopicFilter`) and omits unreleased `main`-only changes.

## [0.7.15] - 2026-12-31

No wire-format, public API, HTTP or CLI API changes versus `0.7.14`. Keeps `ant-quic = "~0.37.3"`.

### Fixed

- **Wave-2 handshake recovery and signed IHAVE reduction** (XX-316 P0 #4, #175, x0x #2468): wakes the key-cache control flusher as soon as a new authenticated session is observed on send or receive, treats verified `Control::Capabilities` as satisfying `Hello` ordering, adds bounded exponential backoff retries (1 s, 2 s, 4 s, 8 s; max 4) for lost `Hello`/`Capabilities` frames and confirmation echoes without spamming legacy peers, and recovers from one-sided session state loss by re-acking and replaying cached local adverts once the peer re-confirms. For remaining non-Wave-2 peers on unregistered Normal/Bulk topics, coalesces signed `IHAVE` flushes to 300 ms, applies `WAVE2_D_LAZY_CAP` sampling (preserving owed targets across retries), skips peers already excluded as sender/advertiser for the entire batch, and preserves unhinted unsigned control-batch encoding for Critical/Bulk retained-announce and late-local-offer `IHAVE`s.
- **PRUNE backoff survives a reconnect** (XX-316 P1 #8, #177): disconnect cleanup previously deleted a peer's `PRUNE` backoff along with its topic membership, letting a peer that had refused eager traffic be re-promoted as soon as it reconnected. The unserved part of the 10 s backoff (whether set by a wire `PRUNE` or local duplicate demotion) is now parked per topic and peer and resumed when the peer rejoins, forgotten 300 s after the original `PRUNE` regardless of reconnects, and capped at 256 disconnected peers per topic. Send-timeout cooling is still cleared on disconnect.

## [0.7.14] - 2026-12-30

No wire-format changes versus `0.7.13`. Adds a non-breaking, defaulted `#[doc(hidden)] GossipTransport::peer_rtt` hook (returns `None` by default; implemented on `UdpTransportAdapter` and forwarded by `Arc<T>` and `PolicyTransport<T>`). Keeps `ant-quic = "~0.37.3"`.

### Fixed

- **SWIM direct-path probe pacing** (XX-316 P1 #9, #174): after an unanswered direct SWIM `Ping`, direct pings to that peer back off (4 s, 8 s, capped at 16 s) so QUIC standby-relay failover PTO timers can complete, while failure detection stays at 1 s via `PingReq` through healthy helpers. Indirect helper selection skips peers whose own direct path has an unanswered probe past the ACK timeout, preventing multiple dead direct paths from resetting each other's PTO timers. Backoff clears on a direct `Ack` or a new transport `authenticated_session`, and a timed-out indirect probe triggers one bounded direct recheck per periodic probe.
- **RTT-aware PlumTree GRAFT timers** (XX-316 P1 #7, #173): replaces the fixed 80 ms primary and 120 ms fallback Wave 2 `GRAFT` delays with per-peer RTT-aware timers backed by live transport SRTT (`GossipTransport::peer_rtt`, wired to QUIC `connection.rtt()` in `UdpTransportAdapter`). Primary delay is `clamp(1.5 * SRTT + 20 ms, 80 ms, 1 s)` (250 ms default when SRTT is unknown, immune to fast local enqueue durations); fallback waits `max(primary_delay(target), 120 ms)` once a send completes, falling back on the next 20 ms tick if a send fails (`None`, `NotConnected`, `Deferred`, `TimedOut`). Faster advertisers preempt pending primary timers and are tried fastest-first, and bounded per-peer RTT state (4,096-peer sparse LRU, 60 s staleness TTL) clears SRTT on disconnect while retaining send-duration history for `adaptive_timeout`.

## [0.7.13] - 2026-12-30

No wire-format, API or default changes versus `0.7.12`.

### Fixed

- **Per-topic memory** (XX-312): none of the eight per-topic LRU tables preallocates its full capacity any more. A one-message topic now holds about 3 KB of heap instead of about 630 KB, or about 5 KB instead of about 2 MB once it has used every table. Caps and eviction are unchanged. Raises the `lru` floor to 0.18.3, the first version with `LruCache::sparse`.

## [0.7.12] - 2026-12-12

No wire-format change. No gossip source, API or default changes versus `0.7.11`; dependency pin only.

### Changed

- **Moved the `ant-quic` pin to `~0.37.3`** (from `=0.37.2`), picking up `saorsa-labs/ant-quic` #443 (respawn relay-to-direct migration when a superseded relayed connection is re-promoted), #444 (stop GSO batching when the first datagram is below `MIN_PACKET_SPACE`) and #446 (never probe or accept the relay's own address as a direct migration target). The tilde pin accepts later `0.37.x` patch releases.

## [0.7.11] - 2026-12-12

No wire-format change: no new message kind, control op, capability bit or field. Interoperates with 0.7.10 peers in both directions. Design note: `docs/design/refused-topic-prune.md`.

### Added

- **`RefusedTopicFilter` and `PlumtreePubSub::set_refused_topic_filter`.** For a locally refused topic (never a registered ADR-013 legacy-compat topic), inbound `EAGER` is dropped before key-cache miss queuing, ML-DSA verification or `TopicState` creation, and the authenticated sender gets one existing Wave 2 wire `PRUNE(topic)` if it negotiated `CAP_WIRE_PRUNE_GRAFT`. The PRUNE is rate-limited to one per `(topic, peer)` per 10 s and at most 16 per peer per 10 s, with bounded per-peer state. Unmodified 0.7.10 senders already honour that PRUNE and demote the refusing peer from eager to lazy for the topic. Signed and unsigned `IHAVE`, `AntiEntropy`, `PRUNE`, `GRAFT` and `IDONTWANT` on refused topics are ignored before verification, so they create no `TopicState`, arm no GRAFT timers and trigger no `IWANT`. `IWANT` on a refused topic only serves locally originated cached messages (publish-without-subscribe custody) and never adds the requester to the topic's peer sets. Peers without `CAP_WIRE_PRUNE_GRAFT` and unauthenticated ingress get nothing new on the wire.
- `Wave2StatsSnapshot::refused_topic_prune_sent` and `Wave2StatsSnapshot::refused_topic_dropped` counters (additive on the `#[non_exhaustive]` snapshot).

### Fixed

- **Retained-announce and late-local-offer IHAVEs no longer bypass the unsigned control path.** `retained_announce_work()` and `late_local_offer_keys()` work now goes out as unsigned `HopControlOp::IHave` control batches to peers that negotiated `CAP_UNSIGNED_CONTROL_V1`. A one-ID IHAVE drops from about 4-5 KB signed to under 128 B. Legacy peers and registered ADR-013 topics still get signed `IHAVE`s, and the v3/legacy ID partition is unchanged.
- Signed `IHAVE` and `AntiEntropy` on a refused topic no longer verify signatures or allocate a phantom `TopicState` before the topic filter runs.

## [0.7.10] - 2026-12-04

### Changed

- **Pinned `ant-quic` to `=0.37.2`** (from `=0.37.1`), picking up `saorsa-labs/ant-quic#407` Easy ↔ Hard linear-delta symmetric port-spray fixes (deterministic observed-port ordering, per-IP opener budget `16 -> 48`, relay-IP exclusion and ascending overflow cap in `local_punch_candidates`, and dual-stack multi-port target IP selection). `crates/pubsub/src/` is byte-identical to `0.7.9` with no gossip wire-format or API changes.

## [0.7.9] - 2026-12-03

### Changed

- **Pinned `ant-quic` to `=0.37.1`** (from `=0.37.0`), picking up `saorsa-labs/ant-quic#406` which fixes dual-stack IPv4-mapped IPv6 (`::ffff:`) address matching across in-connection migration path probing, `PATH_RESPONSE`, standby relay paths, and `PathResponses`. `crates/pubsub/src/` is byte-identical to `0.7.8` with no gossip wire-format or API changes.

## [0.7.8] - 2026-12-03

### Changed

- **Pinned `ant-quic` to `=0.37.0`** (from `=0.36.1`), adopting Phase 3 NAT traversal and dual-stack connectivity (`saorsa-labs/ant-quic#404`, `#405`, ADR-025): `AQPM` v1 coordinated relay hole-punching, bounded Easy↔Hard symmetric port spray, cross-platform OS network-change & sleep-wake monitor, firewall-safe `KeepAlivePolicy::PathAdaptive` with `NodeConfig::keep_alive_policy` plumbing, and `MIT OR Apache-2.0` source header standardization. `crates/pubsub/src/` is byte-identical to `0.7.7` with no gossip wire-format or API changes.

## [0.7.7] - 2026-12-03

### Changed

- **Pinned `ant-quic` to `=0.36.1`** (from `=0.36.0`), picking up `saorsa-labs/ant-quic#403` which heap-boxes `P2pEndpoint` dial, setup, and dial-back reachability futures so downstream async callers stay safely within debug worker and test thread stacks. `crates/pubsub/src/` is byte-identical to `0.7.6` with no gossip wire-format or API changes.

## [0.7.6] - 2026-12-03

### Changed

- **Pinned `ant-quic` to `=0.36.0`** (from `=0.35.0`), adopting Phase 2 NAT traversal & dual-stack connectivity: runtime-toggleable `MasqueRelayServer` with `RelayServiceQuota` and `GlobalRelayRateLimiter`, zero-STUN AutoNAT-v2 peer dial-back (`AQDB`/`AQDP`) and `probe_direct_reachability`, unified pure-Rust PCP (RFC 6887) + NAT-PMP (RFC 6886) + IPv6 pinholes + UPnP IGD port mapping, and always-on `PREF64` / NAT64 synthesis (`saorsa-labs/ant-quic#401`, `#402`, ADR-024).
- **Required `saorsa-pqc >= 0.5.2`** (#158), clearing `RUSTSEC-2026-0620` (`curve25519-dalek`) from the published dependency graph, and hardened `wave2_slow_peer_does_not_block_critical_flush_under_pin2` test determinism. No gossip production code, outbound meter definition, or wire-format changes versus `0.7.5`.

## [0.7.5] - 2026-12-02

### Changed

- **Pinned `ant-quic` to `=0.35.0`** (from `=0.34.0`), adopting Phase 1 dual-stack NAT traversal & MASQUE IPv4↔IPv6 bridging fixes: per-family symmetric NAT & NAT type classification, dual-stack MASQUE forwarding across all three relay loops with `::ffff:` normalization, CGNAT/benchmarking address scope classification, proactive relay selection via `default_relay_addrs`, multi-candidate `connect_with_fallback_candidates` with authenticated `PeerId` verification and multi-coordinator failover, IPv6 candidate filtering/ordering, and `NodeConfig::extra_bind_slots` (`saorsa-labs/ant-quic#399`, `#400`). `crates/pubsub/src/` is byte-identical to `0.7.4` with no gossip wire-format or API changes.

## [0.7.4] - 2026-11-30

### Changed

- **Pinned `ant-quic` to `=0.34.0`** (from `=0.33.0`), adopting dual-stack MASQUE relay server plumbing, Happy Eyeballs v2/v3 direct multi-candidate racing, Wave 3/4 `NodeConfig` knobs, and eclipse-resistant non-blocking bootstrap cache hardening with deterministic BLAKE3 v2 checksums (`saorsa-labs/ant-quic#397`, `#398`, ADR-023). `crates/pubsub/src/` is byte-identical to `0.7.3` with no gossip wire-format or API changes.

## [0.7.3] - 2026-11-29

### Changed

- **Pinned `ant-quic` to `=0.33.0`** (from `=0.32.0`), adopting Wave 4 Phase 4B (`PathStandbyRelayV1` `0x50C7` standby MASQUE relay failover, `saorsa-labs/ant-quic#395`), Phase 4C-1 (`PREF64` / NAT64 IPv4-to-IPv6 synthesis, `saorsa-labs/ant-quic#394`), and removal of the unused `x25519-dalek` / `curve25519-dalek` dependency (`RUSTSEC-2026-0620`, `saorsa-labs/ant-quic#396`). `crates/pubsub/src/` is byte-identical to `0.7.2` with no gossip wire-format or API changes.

## [0.7.2] - 2026-11-29

### Changed

- **Pinned `ant-quic` to `=0.32.0`** (from `=0.31.1`), adopting Wave 4 Phase 4A-3 (`saorsa-labs/ant-quic#392` / `#375`): `InConnectionMigrationV1` non-disruptive relay-to-direct migration without PQC re-handshakes or `AuthenticatedSession` generation rollovers, plus sequence-indexed RFC 9000 §5.1.1 peer CID retirement. No gossip wire-format or API changes from `0.7.1`.

## [0.7.1] - 2026-11-28

### Changed

- **Pinned `ant-quic` to `=0.31.1`** (from `=0.31.0`), picking up `saorsa-labs/ant-quic#390` so loopback-bound sockets and MASQUE hybrid relay sockets no longer open ephemeral `[::]:0` GSO/GRO probe sockets under strict loopback isolation. No wire-format or API changes from `0.7.0`.

## [0.7.0] - 2026-11-28

### Added

- **Hop-local priority hint wire capability (`CAP_PRIORITY_HINT_V1`, #99, #150).**
  Adds capability bit `CAP_PRIORITY_HINT_V1 = 1 << 4` in `saorsa-gossip-pubsub`
  (crate-internal wire capability negotiated via `CapsAdvert`) with a 7-byte
  hop-local prefix (`b"\xffSGPH\x01"` + tag `0 = Bulk`, `2 = Critical`;
  `Normal` stays unprefixed for 0 B steady-state overhead, and tag `1` is rejected
  on ingress). Strips the prefix at the `PolicyTransport::send_to_peer` choke
  point and on ingress in `peek_message_kind`, `inspect_message_header`,
  `dispatch_message`, `recovery_intent_key`, and `handle_local_origin_iwant`,
  exposing `InspectedMessageHeader::priority_hint: Option<TopicPriority>`
  (unauthenticated hint until message verification) so downstream transports
  can prioritize critical control traffic under ingress pressure.
- **Public `GossipRuntime` bulk, lifecycle, PubSub-control, and membership-event APIs (#20, #150).**
  - Adds `GossipRuntime::set_bulk_handler`, `clear_bulk_handler`, and `send_bulk`
    (with re-exported `BulkHandler`).
  - Adds `GossipRuntime::start() -> Result<GossipRuntimeHandle>` with pre-spawn
    `RunningFlagGuard`, bounded `Semaphore(16)` bulk handler concurrency, and
    authenticated PubSub dispatch.
  - Exposes `GossipRuntime::pubsub_admission()` and `pubsub_peer_scoring()`
    sharing the same concrete `Arc` instances as the public trait fields (via
    `impl PubSub for Arc<T>` and `impl Membership for Arc<T>`).
  - Adds a unified `MembershipEvent` broadcast stream (`ActivePeerAdded`,
    `ActivePeerRemoved`, `PassivePeerAdded`, `PassivePeerRemoved`,
    `SwimStateChanged`, `SwimPeerRemoved`) across HyParView and SWIM via
    `GossipRuntime::subscribe_membership_events()`,
    `HyParViewMembership::subscribe_events()`, `SwimDetector::subscribe_events()`,
    and defaulted `Membership::subscribe_events()`.

### Changed

- **Minor version bump (0.6.1 -> 0.7.0) and `ant-quic` pinned to `=0.31.0`.**
  - Upgrades pinned `ant-quic` from `=0.29.0` to `=0.31.0` (bringing MASQUE
    datagram multiplexing `DatagramMuxV1`, header compression & ECN, Wave 4
    Phase 4A-1/4A-2 CID pool 16 + `MultiplexedUdpSocket`, Wave 3 Part B2
    stateless Retry + path-adaptive keepalives, live-epoch & bootstrap
    blocklist APIs, ACK-v2 admission hooks, MASQUE liveness/rate-limit fixes,
    and `chrono` -> `time`).
  - `saorsa_gossip_pubsub::InspectedMessageHeader` adds public field
    `priority_hint: Option<TopicPriority>`. Struct literals in downstream code
    need `priority_hint: None`.
  - README install snippets updated to `saorsa-gossip = "0.7"`.

### Fixed

- **Gate content-bound partition clear on successful handoffs and count unsigned deferred IWANTs (#147, #148).**
- **Upgrade `lru` to `0.18.2+` for `RUSTSEC-2026-0253` (#126, #149).**

## [0.6.1] - 2026-11-25

Hardening of the 0.6.0 capability-gated pure-PQC wire (Wave 2). No wire-format
or public-API changes; fully interoperable with 0.6.0 peers.

### Fixed
- Anti-entropy digests no longer advertise MessageHeader v3 (content-bound
  msg_id) entries to peers that have not negotiated `CAP_CONTENT_BOUND_MSG_ID`:
  the periodic anti-entropy tick now filters topics per selected peer, and
  digest sends retain only v3-capable entries; receivers now also reject a
  MessageHeader v3 on a registered legacy-compat topic, enforcing the existing
  sender rule (#143).
- Under a non-enforcing egress limiter, a legacy IHAVE sibling no longer
  consumes the full batch while its content-bound partition was skipped before
  handoff (serialize/budget/admission skips or partial claims); the flush now
  tracks incomplete content-bound partitions per tick (#145, closes #144).
- Deferred IWANTs to peers that negotiated `CAP_UNSIGNED_CONTROL_V1` are now
  sent as unsigned coalesced control batches, matching the immediate IWANT
  path (#145).
- Removed a vacuous N1 prepare-egress assertion; limiter behaviour remains
  covered by the post-spawn assertions (#145).

## [0.6.0] - 2026-11-25

### Changed

- **Minor version bump (0.5.97 -> 0.6.0).** This release adds public API
  items that can break downstream code:
  - `saorsa_gossip_types::MessageKind` (not `#[non_exhaustive]`) adds
    `Prune = 9`, `Graft = 10` and `IDontWant = 11`. An exhaustive `match` on
    `MessageKind` needs three new arms.
  - `saorsa_gossip_types::MessageHeader` adds the public field
    `created_at_secs: Option<u64>`. Struct literals need
    `created_at_secs: None`.
  - The README install snippets now say `saorsa-gossip = "0.6"`.

### Added

- **pubsub: Wave 2 capability-gated wire (#137, PR #140).** Each Wave 2
  wire feature is used with a peer only after that peer negotiated the
  related capability on the current session.
  - **Capability negotiation.** After `Hello`, a node sends one
    `Control::Capabilities { flags, acked_peer_flags }` on the signed
    key-cache control topic. Flags: wire PRUNE/GRAFT (`1 << 0`), IDONTWANT
    (`1 << 1`), unsigned control batches (`1 << 2`), content-bound
    `msg_id` (`1 << 3`). A capability is used only when both sides
    advertise it. Outbound use also needs the peer to echo our exact flags
    back in `acked_peer_flags`. Capabilities are fixed per session
    generation (a different repeat counts as malformed) and reset on
    reconnect. Wave 2 is on by default;
    `PlumtreePubSub::set_wave2_capabilities_enabled(false)` gives the
    0.5.97 wire.
  - **Wire PRUNE and GRAFT.** A duplicate eager receipt sends a
    rate-limited wire `PRUNE`; an inbound `PRUNE` demotes the sender with a
    10 s backoff. A Wave 2 `IHAVE` arms GRAFT timers that are cancelled when
    the eager copy arrives. An inbound `GRAFT` is accepted only from a peer
    already in the topic mesh, and obeys prune backoff, scoring and the
    eager degree limit.
  - **IDONTWANT for payloads of 1 KiB or more.** A peer that sent
    IDONTWANT for a message does not get it as relay, deferred eager reply
    or `IHAVE` for 10 s.
  - **Unsigned coalesced 1-hop control batches.** IHAVE, IWANT, PRUNE,
    GRAFT and IDONTWANT can go in one unsigned frame (`\xffSGCB\x01`
    marker) over the authenticated ML-DSA-65/ML-KEM-768 QUIC session. Send
    needs the confirmed unsigned-control capability; receive needs the
    peer's advertised capability on the live session. Hard caps: 65,536
    bytes, 64 ops, 1,024 IDs per op, 2,048 IDs per batch; the key-cache
    control topic is not allowed in a batch. New
    `PlumtreePubSub::set_inbound_topic_filter` lets a node skip batch
    operations for topics it does not want.
  - **Content-bound `msg_id` (`MessageHeader` v3).** v3 appends the signed
    `created_at_secs` and sets `msg_id = BLAKE3("saorsa-gossip.msg-id.v3" ||
    topic || payload_hash)` (`MessageHeader::calculate_content_bound_msg_id`).
    v1 and v2 headers serialize byte-identically to before. A receiver
    recomputes the ID before signature verification (a mismatch is
    rejected and the sender is scored as invalid) and accepts a freshness
    window of -300 s / +60 s.
    `ContentBoundMsgIdPolicy::{AcceptOnly (default), PublishV3, RequireV3}`
    is set with `PlumtreePubSub::set_content_bound_msg_id_policy`. A v3
    header is sent only to peers with the confirmed content-bound
    capability; the transport send path refuses it for other peers.
  - **Telemetry.** `PlumtreePubSub::wave2_stats()` (`Wave2StatsSnapshot`)
    and `PlumtreePubSub::confirmed_wave2_session_count()`.
- **Gate test.** `crates/pubsub/tests/wave2_efficiency_gate.rs` is an
  in-process 6-node test. It compares the 0.5.97 wire with Wave 2, and
  checks a mixed fleet of 3 Wave 2 and 3 0.5.97-wire nodes with a strict
  0.5.97 frame decoder. In that test (PR #140 figures), total 1-hop control
  bytes fell about 38-41x across runs and 1-hop control ML-DSA-65 verifications fell to
  zero, with all deliveries kept. These figures come from that in-repo test
  only, not from a real network.

### Compatibility

- Peers on 0.5.97 or older keep working. They never send `Capabilities`,
  so no Wave 2 kind, unsigned batch or v3 header is sent to them, and the
  default `AcceptOnly` policy publishes v2.
- A 0.5.97-or-older peer cannot decode `Control::Capabilities`. Each
  Wave 2 session therefore adds one `malformed_controls` tick on that peer,
  with no score penalty or disconnect. Expect this counter to rise on old
  nodes during a rollout.
- With `PublishV3` or `RequireV3` in a mixed fleet, old peers do not get v3
  messages.
- Known follow-ups (per-peer filtering of v3 IDs in some announce and
  anti-entropy paths, and other hardening) are tracked in #141.

## [0.5.97] - 2026-11-23

### Changed

- **pubsub: Wave 1 zero-wire efficiency (#136, PR #138).** No wire-format
  change and no public API change; all changes are inside
  `saorsa-gossip-pubsub`.
  - **Less eager/lazy churn.** A peer demoted to lazy because it sent a
    duplicate cannot be grafted back for 10 s (`DUPLICATE_PRUNE_BACKOFF`).
    A topic never loses its last eager peer to a duplicate prune while it
    has lazy peers, and degree maintenance rescues a lazy peer if the eager
    set becomes empty.
  - **Preferred peers can be pruned.** At most one healthy preferred peer
    per topic is protected from duplicate pruning. Other preferred peers
    can move to lazy and still get IHAVE.
  - **Cheaper replay drop.** A payload replay that is already known is
    dropped before ML-DSA-65 verification. The replay cache is still only
    written after verification. The dropped message ID goes to a bounded
    TTL dedupe list (not the message cache), and an IWANT that waited for
    it is settled without a peer failure. The existing
    `payload_replay_dropped` ingress meter counts these drops.
  - **SG76 key-cache fixes.** A duplicate frame causes a key ACK only when
    its key equals a key the receiver already verified. The key-cache
    control token bucket is now burst 8, refill 4/s (was burst 2). Key
    references are now allowed on `Critical` topics after the receiver
    acknowledged the signer in the current session;
    `critical_ref_mismatches` counts only cache misses on such references.
    If an acknowledged key was evicted, a `Critical` reference now goes
    through the 5 s pending-key recovery path (before, `Critical` always
    carried the full key).
  - **Verbatim repair.** IWANT replies, deferred IWANT retries and
    anti-entropy repair forward the origin-signed frame as received, not
    re-signed by the relaying node.
- **Mixed-version note.** Receivers older than 0.5.97 still accept key
  references on `Critical` topics, but count each one in
  `critical_ref_mismatches`. Expect that counter to rise on old nodes
  during a rollout.

## [0.5.96] - 2026-11-21

### Added

- **crdt-sync: O(delta) undo for `OrSet` (x0x #2146).**
  `OrSet::begin_undo() -> OrSetUndo<T>` starts an undo log that keeps the
  set's `version`, changelog floor and changelog (O(changelog), O(1) after
  `compact(0)`). `OrSet::save_for_undo(&self, &mut OrSetUndo<T>, &T)`
  saves one element's live and tombstone slots before a change that can
  touch it (first save wins; O(that element's tags)).
  `OrSet::undo(&mut self, OrSetUndo<T>) -> Result<()>` puts back the saved
  slots, `version`, changelog floor and changelog, so the set equals its
  state at `begin_undo` when every touched element was saved; `compact`
  in between is allowed. The cost is O(saved elements and their tags), not
  O(set). `OrSetUndo` is `#[non_exhaustive]` and has `saved_len()`. x0x
  needs this to roll back a refused over-bound KV delta without cloning the
  whole OR-Set. Additive; no behaviour change. The order of entries in the
  set's own (hash-map) serialization can differ after an undo; the
  canonical retained encoding does not.

## [0.5.95] - 2026-11-21

### Added

- **crdt-sync: `OrSet::retained_tags` and `OrSet::changelog_len` (x0x
  #2110).** `retained_tags(&element)` returns a `RetainedTags` with the
  number of live and tombstoned tags the set holds for one element, or
  `None` for a map slot it does not have. The counts give the exact size
  of the canonical retained encoding (`canonical_retained_wire`, fixint
  bincode), and of the set's own encoding while its changelog is empty,
  so an embedding app can keep that size exact in O(touched elements)
  instead of walking the whole set. `RetainedTags` is `#[non_exhaustive]`. x0x needs this for its
  retained-image admission measure. Additive; no behaviour change.

## [0.5.94] - 2026-11-20

### Changed

- **deps: ant-quic pinned to `=0.29.0`** (hybrid MASQUE relay negotiation,
  opt-in migration, Happy Eyeballs; ant-quic #372; needed by x0x). x0x pins
  ant-quic exactly so this crate must match. Dependency bump only; no behaviour
  change in saorsa-gossip. Hybrid relay mode stays off unless the embedding app
  enables it.

## [0.5.93] - 2026-11-19

### Added

- **pubsub: replay and fan-out cause counters (x0x #1964).** Additive fields on
  `PubSubStageStatsSnapshot`: `payload_replay_dropped`, `ingress_by_topic`
  (per topic: `accepted_unique`, `payload_replay_dropped`,
  `distinct_signers_estimate`, top 8 `top_signers`; bounded at 256 topics x 32
  Space-Saving slots + a 256-byte HyperLogLog sketch), `ingress_topics_uncounted`
  and `eager_send_causes` (`publish_fanout`, `publish_targeted`, `relay_forward`,
  `iwant_reply`, `iwant_reply_deferred_retry`, `anti_entropy_push`,
  `stranded_publish_retry`; they sum to `outbound_by_kind["eager"].msgs`).
  Instrumentation only: no wire change and no behaviour change. The payload
  replay lookup stays after the signature verify (see PR for why).

## [0.5.92] - 2026-11-18

### Changed

- **deps: ant-quic pinned to `=0.28.0`** (relay-serving opt-out, ant-quic
  ADR-019; needed by x0x #1642). x0x pins ant-quic exactly so this crate must
  match. Source-compatible with 0.27.x for this codebase (new
  `NatTraversalError::AllRelaysRefused` variant and new pub fields on
  `EndpointStats` / `NodeConfig` are additive; no exhaustive matches on those
  types here).

## [0.5.91] - 2026-11-15

### Fixed

- **transport: let ant-quic choose the NAT fallback strategy (#120).** Removes
  the hard-coded fallback selection; ant-quic now picks the best traversal path
  based on its own connectivity probes. No wire-format change.
- **membership: prune disconnected active peers and repair from passive (#121).**
  Disconnected peers are removed from the active view and filled from passive,
  keeping the fan-out stable after connection loss.
- **pubsub: reject stale IWANT reply send claims (#123).** Claims whose sequence
  numbers have already been superseded are dropped at admission, preventing
  spurious retransmissions.
- **pubsub: Critical Data claims no longer skip cooled peers (#24).**
  Admission already always admits `TopicPriority::Critical`, but the
  claim/gate layer returned `None` while a peer was suppressed (aside from
  the WP6 rate-limited cooldown bypass), so Critical *Data* EAGER sends —
  including TreeKEM Welcome / membership traffic — were dropped and counted
  as `dropped_critical_cooling`. Claim/gate now admits Critical Data as a
  normal attempt through active cooling and in-flight recovery probes,
  without consuming the bypass trickle slot or clearing suppression on
  success. Critical *control* (IWANT/GRAFT/…) keeps the WP6 bypass
  behaviour. No wire-format or public API change.
- **Preserve recovery intents across V3 key-cache retries (#115).** Recovery
  intents are now carried through key-cache miss retries so that V3 recovery
  completes correctly when the key is not yet cached on the first attempt.

### Added

- **pubsub: native per-kind outer-signature verify meters (for x0x#1170 /
  Track E M1).** `PlumtreePubSub::verify_by_kind_stats()` returns a cheap
  `Copy` snapshot of per-`MessageKind` `{attempts, failures, total_ns}`
  counters recorded at the ML-DSA verify call site under the frame's wire
  kind. Counters are cumulative/monotonic (`Relaxed` atomics; never reset by
  a read), lock-free on the receive hot path, and safe across concurrent
  receive workers. The API does not go through `stage_stats()` and takes no
  topic/peer locks. Additive public API only; no wire-format change.
- **pubsub: expose validated `MessageHeader.msg_id` on subscription delivery
  (#100).** Additive `SubscriptionMessage` plus `PubSub::subscribe_with_msg_id`
  / `subscribe_ready_with_msg_id` carry the wire header id beside peer and
  payload. Legacy `(PeerId, Bytes)` subscribe channels are unchanged.
  `msg_id` is `Some` only after the header signature verifies against the
  public key carried in the message (locally signed publish or
  signature-verified inbound); it is a signer-chosen correlation id, not a
  publisher identity, and never a synthesized payload hash. No wire format
  change.

### Changed

- **deps: ant-quic pinned to `=0.27.62`** (additive per-stream
  `connection_generation()`, ant-quic #327; required by x0x #1346).

## [0.5.90] - 2026-10-17

### Changed

- **deps: ant-quic pinned to `=0.27.61`** (receive-path fixes; RFC 9221
  datagram frame-size enforcement).

## [0.5.89] - 2026-10-17

### Security

- **pubsub: a validator refusal now survives payload replays (#116, #117).**
  A topic validator could drop a payload, yet a sender could rewrap the same
  bytes under a fresh outer message ID; payload replay suppression returned
  before validation and left the new message-cache entry serveable, so IWANT
  would serve the refused bytes. The bounded replay cache now keeps the
  original refusal beside the payload digest, and each replay of a refused
  payload has its message-cache entry marked dropped, so refused payloads
  rewrapped under a new `msg_id` keep the refusal and are not served via
  IWANT (or anti-entropy, which shares the dropped flag). The validator still
  runs once per admitted payload; replay TTL, entry limit, accounting and
  accepted-message recovery are unchanged. No wire format or public API
  change.

### Changed

- **deps: ant-quic pinned to `=0.27.60` (#114)**, matching x0x main.

## [0.5.88] - 2026-10-12

### Added

- **membership: a step-by-step JOIN API with one retry ledger per seed (for
  x0x#1321).** `HyParViewMembership::join_dial(&mut JoinLedger, seed)` makes
  one JOIN dial and returns `JoinDial::{Answered(peer), Failed { retry_after,
  exhausted }, Exhausted}`. `HyParViewMembership::join_send(seed, peer)` stores
  the seed address, sends the JOIN frame and adds the peer to the active view,
  and returns `JoinSend::{Joined, SendFailed}`. Between the two steps a caller
  can decide whether the answered peer gets the JOIN frame (x0x checks its
  gossip-plane admission there). One `JoinLedger` keeps each seed address's
  attempts (`JOIN_MAX_ATTEMPTS` = 10) and backoff (`JOIN_INITIAL_DELAY_MS` =
  100, doubled after each failed dial up to `JOIN_MAX_DELAY_MS` = 30 000)
  across the caller's candidate changes. Only a failed dial grows the backoff;
  a failed send allows the next attempt at once.
  `JoinLedger::record_loss(seed)` reports that the answered peer lost its
  connection before the JOIN frame went out; it starts a per-seed loss
  cooldown (100 ms, doubled after each loss up to 30 s, plus the same jitter)
  that answered dials do not reset (x0x D252). `JoinLedger::ready_at(seed)` is
  the later of the dial backoff and the loss cooldown; `join_dial` makes no
  dial before it (`JoinDial::NotReady`, no attempt used). Both steps are safe
  to drop and spawn no task. The local commit (active view, passive demotion,
  SWIM alive mark; also the body of `Membership::add_active`) takes all its
  locks before its first change and does not await after that, so neither a
  drop nor a runtime shutdown leaves the views half updated. A drop while it
  waits for a lock changes nothing; the seed can then have the JOIN frame. It
  does not hold one of its locks (SWIM state, active view, passive view)
  while it waits for another: it takes them with `try_write`, and when one is
  busy it releases the others and waits for that one alone. So, in normal
  rounds, view contention does not delay SWIM. After eight busy rounds it
  waits in the fixed order (SWIM state, then active, then passive), which
  bounds the retries; in that fallback it can hold SWIM state while it waits
  for the active view, and the active view while it waits for the passive
  view. `active_view()` can read as empty during the commit's synchronous
  changes, while a writer waits in the active view's fair queue, and during
  the fallback's passive wait (ADR-015).
  `Membership::join` keeps its signature and behaviour and now runs on these
  steps; a differential test compares it frame for frame, side effect for
  side effect and backoff for backoff with a verbatim copy of the 0.5.87 loop
  and `add_active`. As in 0.5.87, its success path needs no entered Tokio
  runtime; its backoff sleeps use a Tokio timer. See ADR-015.

### Fixed

- **membership: an on-time SWIM ACK no longer loses to the probe timeout.**
  The probe-timeout task scans the pending probes and then takes the SWIM
  state lock. An ACK that arrived between the two still had its sender
  marked Suspect. For each overdue probe the task now takes the probe table
  (read) and then the state lock, and re-checks that the same probe is still
  pending; `handle_ack` / `handle_ack_response` clear the probe before they
  mark the peer alive. So an ACK that cleared the probe after the scan is
  seen by the re-check, and a later ACK marks the peer alive after the
  timeout's write. Both waits are fair, so a busy probe table delays the
  re-check but cannot skip it: the first scan that finds an overdue probe
  decides it.

## [0.5.87] - 2026-10-04

### Fixed

- **pubsub: claim-skipped local publishes are announced within one flush (#104, #105; for x0x#857).**
  A local publish whose eager candidates were all claim-skipped is now
  advertised to them by IHAVE within one flush, so it no longer waits for anti-
  entropy. That wait caused 22–60 s pub/sub stalls after a whole-network restart.
  Deferred IWANT replies are retried independently of the byte limiter, through
  the bounded-send path, with the Critical gate engaged. Retry work is detached and
  bounded (8 per tick, rotating cursor). Each reply is owned by a token-owned
  claim shared by IWANT serves and retries, so a stale completion has no side
  effects beyond its own custody entry. Unadvertised announce targets are kept,
  with a 30 s TTL, until handoff. The probe-flag leak is fixed. Follow-up: #109.
- **ci: rustc 1.99 `fetch_update` deprecation in a test helper; MSRV job pins uuid 1.26.1 (#108).**

## [0.5.86] - 2026-09-25

### Added

- **pubsub: per-topic preferred eager peer sets (#101, for x0x#890).** A new
  atomic API sets up to 8 preferred eager peers per topic, deduplicated and
  replaced on each call. The full connected lazy plane is kept. Preferred peers
  are protected from lowest-score eviction through periodic maintenance and
  lazy-shedding rebalance, and from Plumtree duplicate-driven demotion. The
  health/cooling veto stays authoritative. The topic-local eager ceiling is
  max(configured, retained preferred) and is restored when the set is cleared.
  Topics without a preferred set behave as before. The existing single-peer API
  now keeps its preference instead of applying it once.

## [0.5.85] - 2026-09-22

### Added

- **pubsub: negotiated outer ML-DSA key references (#76).** Authenticated
  peers exchange signed, legacy-decodable Ping controls on a reserved internal
  topic. A peer receives key references only after a reciprocal capability
  Hello and an acknowledgement of the exact signer key on that connection
  generation. Cold and Critical frames carry a full key; a missing reference
  uses bounded, rate-limited key recovery before normal signature verification
  and delivery. Reference frames a receiver's own priority table disagrees
  with (Normal at the sender, Critical here) are counted
  (`key_cache_stats().critical_ref_mismatches`) and resolved through the same
  cache path instead of being dropped, and Response entries no session asked
  for are dropped and counted
  (`key_cache_stats().unsolicited_response_keys`) so they cannot evict
  resolved keys. Unknown and legacy destinations retain their existing v1/v2
  bytes, while the signed header and application payload (including x0x inner
  V2 author proofs) are unchanged. Per-peer byte admission and metering use
  the encoded wire length.

### Changed

- **pubsub: `outbound_publish_origin.local_bytes` / `relay_bytes` changed
  meaning — per-peer-attempt wire bytes, not once-per-publish serialized
  bytes.** Each attempted peer send now adds that destination's encoded frame
  length (reference and legacy frames differ per destination), so one publish
  fanned out to N peers shifts these meters by roughly N× the serialized
  size. x0x meter consumers must not read them as per-publish volumes.

### Fixed

- **pubsub: preserve the full connected topic membership while selecting an
  eligible preferred eager peer.** The new atomic
  `set_topic_peers_with_preferred_eager` API keeps every plane-cleared peer
  eager or lazy, retains scores, cooling, suppression, and IWANT state, and
  displaces an eager peer to lazy without exceeding the configured eager
  ceiling. Repeating the same reconciliation is idempotent; absent, cooling,
  and score-ineligible preferences are not promoted.
- **pubsub tests: use the message ID actually cached by a local publish.** The
  disabled-limiter invariant no longer recalculates an ID across the
  one-second message-ID epoch. A controlled next-epoch negative arm and exact
  EAGER/IWANT frame assertions retain coverage of all three send phases.
- **Leaf recovery acceptance: prove shed EAGER recovery through IHAVE/IWANT.**
  The isolated Linux fixture and custody checks exercise bounded lazy repair
  without weakening the production admission or byte-budget paths.

## [0.5.84] - 2026-09-21

### Fixed

- **pubsub: a disabled Leaf egress limiter now costs zero per-frame mutex
  acquisitions, zero extra all-shard topic write locks, and bounded
  late-local-offer catch-up work (relay dispatch latency regression vs
  0.5.82).** On the 6-node x0x testnet (all relays, limiter disabled via
  `configure_leaf_egress(None)`), 0.5.83's DM-pair failure rate rose ~2.5×
  over 0.5.82 (25/240 vs 10/240 interleaved A/B) with no throughput
  regression — pointing at dispatch-path lock contention, not bytes.

  - `LeafEgressLimiter::enabled`/`enforcing` are now lock-free atomic
    mirrors written only inside `configure()`; `validate_reservation` and
    `record_send_outcome` return before touching the state mutex when the
    limiter is disabled. Previously every outbound frame took the single
    limiter `Mutex` ≥3 times (enabled/enforcing checks, fence, outcome),
    serialising dispatch on CPU-saturated 2-vCPU relays. The transport
    fence's generation check for reservations minted before a reconfigure
    is unchanged and documented.
  - The 100 ms IHAVE flush no longer takes a second all-shard `write_all()`
    for `flush_deferred_eager_replies` when the limiter is disabled —
    deferred replies cannot exist without it. The IWANT-serve path likewise
    skips its per-served-message topic write lock when disabled, and
    `prune_deferred_iwants` early-returns on empty maps.
  - Late-local-offer catch-up (new in 0.5.83) is bounded: offers under a
    failure backoff are skipped; at most 4 offers page per flush tick; the
    LRU scan runs under the narrow per-topic shard lock with sort/sign/send
    outside it (never under `write_all`); a failed hand-off pages the cursor
    forward and applies an exponential backoff (1 s → 16 s cap) instead of
    re-driving scan+MLDSA-sign+send at the 100 ms tick rate;
    `has_live_local_origin` is O(1) via a maintained cache counter instead
    of a full LRU scan under the topic write lock.
  - A failed IWANT send now KEEPS its outstanding claim under an
    exponential retry backoff (1 s → 16 s cap, ≤8 attempts per 60 s
    window PER ADVERTISER — the backoff schedule is keyed on the failing
    peer, so alternating advertisers can exceed 8 attempts for one id,
    bounded only by the 60 s claim lifetime from the FIRST request; the
    same arrival-rate ceiling 0.5.83 had) instead of releasing it
    immediately — release let every repeated inbound IHAVE re-request a
    lost id at arrival rate — while remaining releasable once the backoff
    expires (0.5.82 held claims forever).

  Review round 2 (Claude): the IWANT retry backoff is keyed on the FAILING
  peer only — a different peer advertising the id is asked immediately
  (with 15 s Critical DM deadlines, suppressing a healthy source for up to
  16 s was the failure mode this change exists to remove) — and a failure
  no longer refreshes `requested_at`, so the 60 s age sweep bounds claim
  lifetime from the FIRST request. Enabled/enforcing now share ONE packed
  `AtomicU8` (a single Release store, so the pair can never be observed
  torn), an enabled→disabled reconfigure drops stranded deferred custody
  on the next flush via a residue bit (DROPS it — up to 1024 stranded
  deferred replies/IWANTs per topic are cleared, NOT served, because
  serving them would reintroduce exactly the dispatch work the disabled
  state is forbidden to perform; the senders' bounded retries recover),
  the per-tick late-offer cap rotates round-robin across the sorted
  candidate set instead of starving late-ordered peers, and
  advance/backoff page the LIVE offer's cursor (a re-queue between
  snapshot and outcome no longer re-signs the same page every tick).

  Review round 3 (Claude): two r2 regressions fixed. (1) A HEALTHY
  outstanding IWANT claim is never stolen — an advertiser takeover is
  allowed only when the current claim is in a failed state
  (`retry_not_before` armed); previously every extra advertiser of a
  multi-advertiser id triggered a duplicate IWANT plus a full payload
  reply (and an MLDSA verify) each. (2) The late-offer selection under
  the all-shard `write_all()` is O(cap) again: candidates are ranked on
  a rotating byte-ordered key ring (flusher-local state, replacing the
  process-global cursor) and at most 4 are ever retained while every
  shard is write-locked — r2 collected every non-backed-off offer
  (≤ 1024 per topic) before truncating after the lock drop.

  Review round 4 (CI red under plain `cargo test`): the `cfg(test)`
  instrumentation counters (limiter state-mutex acquisitions, flush
  `write_all` takes, the write-all-held flag, late-offer scan counts,
  collected-peak) were process-global statics, so other concurrently
  running tests' traffic landed in the same counters (nextest's
  process-per-test had hidden that). They are now PER INSTANCE — a
  cfg(test) field on `LeafEgressLimiter` and a cfg(test)
  `TopicContentionInstrumentation` owned by each `ShardedTopicMap` —
  and the exact-count tests disable the instance's own background
  flusher so only the driven ticks are measured.

- **pubsub: fair recovery-intent admission with bounded displacement.**
  Intent admission in the Leaf egress limiter was first-come-first-served
  up to the class caps with no eviction, so while a class was saturated a
  newly observed, otherwise-eligible IHAVE/IWANT target was refused with
  `IntentLimit` for up to the 120 s intent lifetime regardless of byte
  budget — metadata starvation of exactly the new targets a busy relay
  most needs to start serving. When a class is full, the limiter now
  admits a newcomer from an under-represented target peer by displacing
  the least-work still-pending intent (lowest charged bytes, then
  youngest) of the most-represented peer. There is exactly one fairness
  dimension — the peer — so the per-peer count multiset strictly
  improves on every displacement and ping-pong is impossible by
  construction; a fully charged intent awaiting its owner's claim is
  never a victim. Displacement is rate-limited by a per-class token
  bucket (burst 8, then one per 2 s on the limiter's existing virtual
  clock) because fresh PeerIds are free; an empty bucket refuses with
  `IntentLimit` as before. A displacement-admitted Ordinary newcomer
  takes over the front of the ordinary charging rotation and keeps it
  until its frame is fully charged or leaves the map — a partial first
  charge no longer sends it to the back of the rotation. The promotion
  is keyed to the admitted intent itself (never its topic/scope, so a
  stream of fresh PeerIds sharing one topic cannot keep it alive
  through same-scope successors), at most one is outstanding, later
  newcomers never inherit it, and a hard cap of ceil(frame/quantum) + 1
  slot visits — counted on every visit to the promoted scope, whichever
  of its intents the slot serves — bounds every hold to one admitted
  frame's worth of bytes. Victims are removed through the expiry path's
  bookkeeping, their escrow stays non-refunding, and their owners
  observe displacement exactly as they observe expiry. New counters
  `LeafEgressSnapshot::intent_displaced` and
  `displacement_rate_limited`; `queue_overflow` keeps counting refusals
  only. Unreachable under `ObserveOnly`, where nothing registers intents.

### Known Issues

- **pubsub: displacement token bucket is per-class global.** A
  fast-polling attacker (10 ms poll interval) can take nearly every
  displacement token in its class, so a slow-polling legitimate newcomer
  degrades to the pre-fix behaviour (never worse than FCFS refusal);
  the non-adversarial worst case is ~2 s of admission delay per
  concurrent newcomer.
- **pubsub: a promoted scope holds the rotation front for its whole
  frame.** Promotion now ends only when the promoted frame is fully
  charged (or leaves the map), which is what makes a partial first
  charge safe — but it also means each displacement-admitted frame
  holds the front for frame ÷ quantum ordinary-slot visits. Under a
  one-fresh-PeerId-per-second attack with re-polling incumbents (7:1
  critical/ordinary split, virtual clock), rotation-head completions
  measured 50 clean vs 1 under attack across 32 displacements; the
  reviewer's probe shape measured 60 → 13 with displacement disabled →
  2 with displacement enabled. Candidate mitigations (not implemented):
  per-peer displacement-token fairness, or letting displacement victims
  keep their rotation position on re-admission.

## [0.5.83] - 2026-09-18

### Added

- **pubsub: optional Leaf egress serialized-byte budgets, enforcement opt-in
  (#82, x0x#504).** A Leaf node can now account for the serialized bytes it
  puts on the wire per topic and wire purpose, and — only when an operator
  asks for it — shed forwarded relay traffic once that budget is exhausted.

  Enforcement is opt-in by construction. `LeafEgressConfig` carries a
  `BytePolicy`, which defaults to `ObserveOnly`: the budget accounts and
  meters every send but never denies one, however far over budget. A non-zero
  `hard_bytes_per_second` on its own therefore never starts dropping gossip —
  measuring egress is not permitted to change what the node does.
  **Under `ObserveOnly`, observable send behaviour — what is sent, to whom,
  and whether it waits — is identical to a node with no budget configured;
  only the meters differ**, and that invariant is asserted by test against an
  unbudgeted control.

  `BytePolicy::ShedNormal` enables shedding, and only for *forwarded* Normal
  and Bulk traffic. Critical-class topics (DM inbox, control plane),
  locally originated publishes, own-inbox delivery and targeted sends are
  never shed: they are either this node's own speech or traffic whose loss is
  a hard error. Protected sends are charged, never wait for budget, and carry
  a real reservation. Sends the budget would have denied but policy protected
  are counted in `LeafEgressSnapshot::shed_suppressed`, which is the headroom
  enabling `ShedNormal` would buy — and the only signal that an `ObserveOnly`
  budget is being exceeded at all.

  New public API on `saorsa-gossip-pubsub`: `BytePolicy`, `LeafEgressConfig`
  (with `Default`), `LeafEgressSnapshot`, `LeafEgressPurposeSnapshot`, and
  `PlumtreePubSub::{configure_leaf_egress, leaf_egress_snapshot}`. No
  behaviour changes for consumers that do not configure a budget.

- **crdt-sync: deterministic retained OR-Set encoding (#81).** New
  `OrSet::canonical_retained_wire()` returning `CanonicalRetainedOrSet<T>`, a
  bincode-layout-compatible retained state that preserves every live tag and
  tombstone while normalizing local delta-generation bookkeeping. Existing
  receivers can deserialize it directly as `OrSet<T>`.

### Changed

- **BREAKING (source, struct literals): `pubsub::FanoutCounts` gained four
  public fields** — `candidates`, `byte_rejected`, `admission_dropped` and
  `claim_skipped` — so every peer entering a fan-out lands in exactly one
  bucket and a fully byte-deferred fan-out stays distinguishable from empty
  membership. Code that constructs `FanoutCounts` with a struct literal, or
  matches it exhaustively, must be updated; `FanoutCounts` derives `Default`,
  so `..Default::default()` and field reads are unaffected.

### Known issues

- **Recovery intent admission is first-come-first-served, so a saturated
  intent map can starve a new target for up to 120 s under `ShedNormal`.**
  `DEFAULT_MAX_INTENTS` (1024) is enforced with no eviction and no
  reservation for scopes with no outstanding intent, so while the map is full
  a newly observed, otherwise-eligible target is refused with
  `IntentLimit` regardless of available byte budget. The absolute intent
  lifetime added in this release bounds the exclusion at
  `2 x MAX_CACHE_AGE_SECS`; it does not make admission fair. This affects
  only nodes that opt in to `BytePolicy::ShedNormal` under sustained recovery
  load, and is tracked separately.

## [0.5.82] - 2026-09-14

### Fixed

- **presence: `stop_beacons()` aborts and reaps a beacon that outlives the
  5 s shutdown grace (#25, x0x#116).** The beacon `JoinHandle` was moved
  into the 5 s join timeout, so on expiry it was dropped — detaching a
  beacon mid-broadcast (the per-send timeout alone is 15 s) that could then
  outlive a caller that had already awaited `stop_beacons()`. The handle is
  now borrowed; on the timeout path `stop_beacons()` aborts and awaits it,
  guaranteeing the task is stopped before the (still-`Err`) return.

## [0.5.81] - 2026-09-14
### Fixed

- **pubsub: rate-limited recovery path during peer suppression (WP6).**
  A peer in send-suppression cooldown previously received neither EAGER
  pushes nor lazy IHAVE/anti-entropy sends for the entire cooldown, so a
  message published while the peer was cooling was undeliverable until the
  cooldown expired (observed live as ≥96 s CRDT propagation stalls between
  three healthy WAN peers). The per-(topic, peer) claim gate now admits at
  most one `CooldownBypass` send per 5 s
  (`PEER_COOLDOWN_BYPASS_MIN_INTERVAL`) while suppression is active, so
  IHAVE announces, anti-entropy digests, and cached-message serves trickle
  through and a healthy-again peer converges on the anti-entropy timescale
  (~30 s). A successful bypass send delivers data and decays the cooldown
  memory but does **not** clear the suppression: full eager fanout still
  waits for cooldown expiry plus one successful recovery probe, and bypass
  timeouts do not escalate the cooldown. New stage-stats counters
  `cooldown_bypass_probes` / `cooldown_bypass_successes` make the path
  observable in diagnostics snapshots. Supersedes PR #29.
  Round 2 (PR #71 review): the bypass was unreachable on Bulk-priority
  topics — `admit_bulk` dropped with `PeerCooled` before the claim layer
  ran — so the admission gate's cooled check now exempts a bypass-due
  peer exactly as it exempts a probe-due peer (issue #63 pattern), and
  the trickle reaches the transport on Bulk topics (the
  `dropped_bulk_peer_cooled` traffic). The bypass rate-limit slot is
  consumed (and counted) only after an outbound permit is actually
  acquired, so budget pressure no longer burns the 5 s window or
  over-reports `cooldown_bypass_probes`. Probe-allowance safety is the
  `suppressed_until > now` / `<= now` split in `claim_send_attempt_at`
  (the recovery-probe arm is unreachable while suppression is active);
  the in-flight-probe term is defense-in-depth, not the guarantee.
  Test-only fallback constants folded here: `PEER_SUPPRESSION_COOLDOWN`
  120 s → 30 s and `PEER_SUPPRESSION_BACKOFF_MAX` 1800 s → 300 s — used
  only by the `#[cfg(test)]` legacy timeout wrappers; production paths
  always supply `AdaptiveCoolingConfig`.
- **pubsub: the pre-verify dedupe fast path no longer takes the per-topic
  shard WRITE lock on a cache miss (#58, x0x #656).** The x0x #674 Design-B
  fast path (`handle_eager_admitted`) acquired `write_topic` before
  knowing whether the msg_id was cached — but ~72% of inbound EAGER frames
  on a bootstrap are cache MISSES, so the common case paid a write
  acquisition (and its contention) for a read-only lookup. Measured on the
  live 6-node fleet, `pubsub_stages.dedupe_lock_acquire.total_ns`
  accumulated 4.12 s of wait per wall-second per daemon — comparable to
  the relay republish cost x0x #674 C2/C3 just eliminated — and every
  bootstrap daemon averaged 45–68% of a vCPU. The probe now takes the
  shard READ lock (`read_topic`), and the write lock is acquired only
  where mutation is actually required: when the probe HITS (the duplicate
  branch must `touch` + PRUNE the sender, re-checked under the write lock
  so a TTL/bounds eviction between probe and upgrade falls through to the
  verify path exactly like a post-TTL arrival) and when a novel frame
  reaches the post-verify dedupe/cache insert, whose double-checked
  re-check under the write lock is unchanged — two threads probing the
  same unseen msg_id still result in exactly one admission. Instrumented
  profile at a true 72/28 miss/duplicate split over 128 frames (92 novel
  + 36 duplicates): write acquisitions drop from 220 (origin/main,
  transplant-verified) to 128 — a 41.8% cut — and read-probe
  acquisitions go from 0 to 128, i.e. the miss path takes zero
  fast-path write acquisitions. New counter split for the fleet:
  `PubSubStageStatsSnapshot::dedupe_lock_acquire_read` records read-probe
  acquisitions separately from the write-side `dedupe_lock_acquire`, so
  the effect is directly observable in `/diagnostics/gossip`. Dedupe TTL
  and eviction policy are untouched.

- **pubsub: `peer_scores_v2` gains a working bound; churned-member
  cooling/score pruning and a pending-IHAVE cap tighten the TopicState
  footprint (#41, x0x #368, x0x#697 family).** The x0x heap profile
  showed ~62 MB/h of TopicState growth on a NAT'd node with 10,412
  retained `peer_scores_v2` entries against ~20 live connections after
  3.9 days. What was already bounded on main and is NOT claimed here:
  per-topic message caches (count+bytes+TTL), per-topic `peer_scores`
  (`clean_cache` drops entries whose send-side evidence is older than
  `PEER_SCORE_RETENTION` = 2400 s), and expired probe-free non-member
  cooling entries (`clean_expired_peer_cooling`). What this adds:
  - `peer_scores_v2` (the X0X-0071 engine, previously insert-only with
    no removal path at all): entries for reaped topics are dropped
    immediately, and churned non-member entries age out one hour after
    the peer's last scoring EVIDENCE (any `record_*` / `note_mesh_join`
    call — `PEER_SCORE_V2_RETENTION`). The idle clock is a dedicated
    `last_activity` stamp the metrics path never touches: round 2 found
    the first version used `last_decay_at`, which `snapshot()` rewrites
    on every entry, so x0x's 5 s `stage_stats()` poll kept the window
    from ever elapsing (500/500 churned entries retained across 20
    poll-then-prune cycles). Live mesh memberships are always retained
    regardless of age; an actively misbehaving non-member keeps its
    P4/P7 history while it keeps offending; weights, decay, and
    composite scores are unchanged.
  - Per-topic `peer_scores`/`peer_cooling` churn pruning on the idle
    sweep, faster than the 2400 s evidence TTL for the common case.
    Cooling follows one predicate: members keep their cooling state
    unconditionally (an expired, probe-due member entry survives so the
    member still receives its recovery probe and keeps the adaptive
    backoff escalation — #62/#63); churned entries are kept only while
    they carry live meaning — an active cooldown or a recovery probe
    whose outcome is pending. Churned entries whose suppression is NULL
    (exactly what a first send timeout creates) and expired probe-free
    entries are pruned; the expired/probe-free removal matches
    `clean_expired_peer_cooling`'s rule, which also clears the peer's
    suppression-diagnostics row.
  - The pending-IHAVE queue (previously an uncapped `Vec`) is now a
    bounded `VecDeque` capped at `MAX_PENDING_IHAVE` (one full flush
    batch); overflow drops the OLDEST ids — the stalest advertisements —
    and every dropped id is counted in the new
    `PubSubStageStatsSnapshot::pending_ihave_dropped` so sustained
    overflow (an all-eager topic, admission denial under congestion) is
    observable.

- **pubsub: background tasks now have a shutdown lifecycle — the IHAVE
  flusher no longer livelocks after transport shutdown (#42, x0x #368,
  #371).** `spawn_ihave_flusher` (and its siblings: cache cleaner, degree
  maintainer, anti-entropy, connected-peers refresher) dropped their
  JoinHandles and looped forever with no cancellation path. After the
  transport shut down, every flush attempt failed ("node not
  initialized"), was logged at WARN and retried — saturating all runtime
  workers (~10 Hz per LAN peer, +700 MB RSS during shutdown, ~10 MB of
  WARN logs in seconds) and preventing SIGTERM exit; x0x shipped a 5 s
  force-exit watchdog as an interim. Since `ValidationAction::LazyForward`
  (0.5.79) the flusher is also the relay's delivery path, so a flusher
  that spins after shutdown is a delivery defect, not just a shutdown
  nuisance. Every background task now `select!`s on a `watch` shutdown
  token at its scheduling points (the initial jitter sleep and each loop
  tick), its handle is retained, and the new
  `PlumtreePubSub::shutdown()` signals the token and joins every task
  under one shared 1 s deadline — a straggler is aborted (`SendAttemptClaims`'
  Drop releases in-flight recovery probes, so an abort cannot strand probe
  state), so shutdown can never hang and always fits the 5 s x0x
  force-exit budget. Idempotent; returns a `PubSubShutdownReport`
  (joined/aborted) so embedders can verify. Terminal-error detection by
  string-matching the opaque transport error is deliberately avoided —
  embedders close their transport and call `shutdown()`, in either order.
  Round 2: the flusher's shutdown arm now runs ONE FINAL FLUSH before
  exiting — since `ValidationAction::LazyForward` the flusher is the
  relay's delivery path, so the trailing interval's batch is no longer
  dropped on a live transport — and the flush itself is abort-safe: it
  snapshots its work (pending IHAVE ids and the #59 withheld-eager
  announce entries) under the topic lock and only consumes them once the
  send tasks have been handed off, so an abort past the shutdown grace
  leaves the batch pending for the next flusher instead of losing it
  (a lost batch was lost delivery until anti-entropy).

### Changed

- **pubsub: WAN-realistic send-timeout tunables (PR #29 round 2 — live
  fleet change, split from the cooldown-bypass PR #71).** Bootstrap
  nodes on WAN paths (Hetzner→DigitalOcean, 330–560 ms RTT) accumulated
  12k–33k budget-pressure/cooling events per day under constants tuned
  for low-latency meshes. `PER_PEER_REPUBLISH_TIMEOUT` 2500 ms → 4000 ms
  (~7 RTTs of headroom on the worst observed hop; also moves the x0x
  #613 stranded-publish retry from 5 s to 8 s, since it waits 2× the
  budget — and note `adaptive_timeout` ignores this floor once RTT
  samples exist); `PEER_TIMEOUT_THRESHOLD` 5 → 8 and
  `PEER_TIMEOUT_WINDOW` 30 s → 60 s, retuned together: the maximum
  inter-timeout interval that can still trip cooling is
  window/(threshold−1), so threshold 8 alone would have shrunk it from
  7.5 s to 4.29 s and retired timeout cooling for precisely the WAN
  peers it targets; the 60 s window restores the 7.5 s baseline with
  margin (8.57 s). Unlike the fallback cooldown constants folded into
  PR #71, these are production constants — every send-timeout path reads
  them. **Fleet observation of the suppression-entry rate is required
  before merge.**

### Added

- **pubsub: regression test pinning the #32-before-replacement ordering in
  `cooling_floor_blocks_at` (#65).** PR #64 round 1 ran the graft-eligible
  replacement gate before the #32 last-peer check and the entire suite
  still passed — the invariant that was that review's blocker could
  regress silently. `cooling_floor_blocks_last_peer_even_with_
  graft_eligible_replacement` fails under the round-1 ordering (verified
  by mutation) and passes as shipped: the last eligible eager peer stays
  protected even while a graft-eligible lazy replacement exists, through
  both the predicate and the full timeout path.

## [0.5.80] - 2026-09-13

### Fixed

- **pubsub: the issue #32 cooling floor is now a replacement gate — a
  locally subscribed topic no longer demotes an eager peer below its
  maintenance target degree unless a graft-eligible lazy peer can
  backfill the vacancy (#62, x0x #611).** The floor previously fired only
  when suppressing a peer would *empty* the eligible eager set. With a
  consumer-configured max eager degree of 2 (x0x Leaf), the healthy mesh
  is exactly two peers, so a single suppression locked the topic at
  degree 1 for at least the 120 s cooldown: the cooled peer fails
  `can_graft_peer_at` even after cooldown expiry (suppression clears only
  on a successful recovery probe), `maintain_degree_at` had nothing to
  promote, and the only escape was the remote peer initiating traffic.
  `cooling_floor_blocks_at` now evaluates, in precedence order: (1) the
  original issue #32 arm — never suppress the last eligible eager fan-out
  target, with no exemptions: not for a graft-eligible lazy replacement
  (a replacement is only potential until a graft actually happens) and
  not for a `PeerHealth::Dead` peer; (2) a replacement arm — the floor
  never engages when a lazy peer passes the same `can_graft_peer_at` gate
  `scored_lazy_peers_at` applies, so cooling then behaves exactly as
  before, as a replacement the maintainer backfills; (3) a widening —
  block a suppression that would drop the eligible set from exactly the
  target degree (`min(MIN_EAGER_DEGREE, max_eager_degree)`) to below it
  with no replacement available. An already-under-target mesh is still
  allowed to cool in (3): pinning a timing-out peer cannot restore a
  degree the peer population does not support, and the eligibility-time
  rescue plus zero-fan-out counters remain as backstops. **Dead peers are
  exempt from the replacement requirement but not from the last-peer
  floor (x0x #656):** a peer the health oracle has declared Dead cannot be
  a useful eager delivery path, so pinning it as the "protected" peer
  would degrade fan-out instead of preserving it; its fast-suppress
  consults the issue #32 arm directly and therefore still never removes
  the final eligible target.

- **pubsub: Bulk-priority topics can now self-recover from cooling — a
  peer whose cooldown expired is admissible for exactly one recovery
  probe per expiry (#63, x0x #611, #288, #442).** The admission gate was
  fed `is_peer_suppressed_at`, which stays `true` after cooldown expiry
  until a recovery probe *succeeds*, and `admit_bulk` drops cooled peers
  — so no send was ever attempted, the probe was never claimed, and the
  peer stayed suppressed from our side forever unless the remote peer
  initiated traffic or the transport disconnected. On Critical-priority
  topics admission still admits a cooled peer, so the probe fired and
  recovery happened after the cooldown; on Bulk topics (every x0x
  announce/discovery lane: `x0x.machine.announce.v2`,
  `x0x.user.announce.v2`, `x0x.discovery.groups`, `x0x/release`,
  `x0x/caps/v1`) there was no self-driven escape at all. The admission
  call sites now feed a probe-due view (`is_peer_cooled_for_admission_at`):
  a peer whose cooldown expired with no probe in flight reads as not
  cooled, the claim layer (`PeerCoolingState::claim_send_attempt_at`,
  unchanged) converts exactly one such admission into the RecoveryProbe,
  and while that probe is in flight — or a new cooldown is running — the
  peer reads as cooled again. The exemption is therefore bounded at one
  probe per cooldown expiry and the fail-closed intent is preserved for
  all other Bulk traffic; a failed probe re-suppresses with backoff
  exactly as before. Normal and Critical priorities ignore the cooled
  flag entirely, so their behaviour is unchanged.

## [0.5.79] - 2026-09-13

### Added

- **pubsub: `ValidationAction::LazyForward` — deliver + cache + serve,
  withhold the eager re-publish, announce via IHAVE instead (#59, x0x
  #674 C2).** A relay (a node forwarding traffic for a topic it does not
  consume) previously had only bad options: `ForwardAndDeliver`
  eager-republishes every relayed message to the full eager set (the
  fleet-CPU hot path x0x #674 exists to cut), `DeliverOnly` also
  withholds the IHAVE (subscribers behind the relay learn nothing), and
  `Drop` makes the payload never-serveable. `LazyForward` keeps local
  delivery, caching and IWANT service unchanged, empties the eager
  re-publish set exactly as `DeliverOnly` does, but still pushes the
  msg_id to `pending_ihave` AND records the withheld eager peers as
  direct IHAVE announce targets (new per-topic `lazy_withheld` state,
  bounded at `MAX_IHAVE_BATCH_SIZE` like `stranded_ihave`, deliberately
  separate from it — that path's bounded retry re-sends cached EAGER
  wire bytes, exactly what this verdict withholds). `flush_ihave_batches`
  merges those targets into the announce fan-out and consumes them
  (lossy, like the batch itself); a pre-flush IWANT pull marks the entry
  served so it is not re-advertised. Delivery guarantee: every
  subscriber learns the id within one 100 ms flush and pulls the cached
  payload on IWANT; anti-entropy remains the backstop. Cost shape: ~one
  IHAVE per withheld peer instead of a full EAGER frame; worst case (the
  peer really missed it) equals today's bytes plus ~100 ms + RTT. No
  wire-format change; 0.41.x/0.42.x peers interoperate (they process
  IHAVE/IWANT today). Metering: `validator.lazy_forward` (global +
  per-topic, beside `dropped`/`deliver_only`) and
  `PubSubStageStatsSnapshot::lazy_ihave_withheld_peers` on the
  stage-stats snapshot. Also fixes the fan-out origin meter to count
  relay bytes only when the eager re-publish actually attempts ≥1 peer
  (a `DeliverOnly`/`LazyForward` verdict previously booked the full
  frame size against zero sends).

## [0.5.78] - 2026-09-12

### Changed

- **PlumTree now dedupes inbound EAGER before the ML-DSA-65 verify
  (x0x #674, Design B).** `handle_eager_admitted` consulted the bounded
  msg-id cache four lines AFTER the signature verify, so every duplicate
  EAGER arrival — including IWANT repair responses, which return as EAGER
  frames carrying the original msg_id — paid a full ML-DSA-65 verify and
  was then dropped. On a measured bootstrap, 28.4% of inbound EAGER
  frames were such duplicates (~5.9% of daemon CPU). The cache is now
  consulted first; a frame whose msg_id is already cached is dropped
  without verifying, still runs the duplicate-EAGER PRUNE against its
  (transport-authenticated) sender, and is counted by the new
  `PubSubStageStatsSnapshot::eager_duplicate_dropped_pre_verify` counter.
  No wire/format change. Safety: msg_id commits to the publisher's
  peer_id and payload and a cache entry only exists for a
  previously-verified message, so a forged frame can only hit an existing
  entry and cannot suppress a genuine message; all duplicate-branch
  effects key on the authenticated sender and only penalise it — an
  unverified duplicate can never prune a different legitimate eager peer.
  Peer-benefiting bookkeeping (recency score, mesh-cooling and
  send-suppression clears via `record_inbound_peer_activity_for_state`)
  still runs only for verified receipts, so forged duplicates cannot
  farm recency or clear cooling. A late duplicate after cache TTL
  eviction still falls through to the normal verify path. The topic lock
  is now released across the verify (short critical section, issue #27)
  and re-checked after it, so concurrent first deliveries of the same
  msg_id keep today's post-verify duplicate handling.


## [0.5.77] - 2026-09-11

### Fixed

- **Stranded local publishes now have a pull path and a bounded retry
  (x0x #613, #611, #336).** A local publish whose EAGER fan-out attempted
  ≥1 peer but succeeded at none (`attempted > 0, succeeded == 0`) used to
  return `Ok` and rely on the pending-IHAVE flush for recovery — but that
  flush advertises to lazy members only, and an all-eager topic has none,
  so the cached message had structurally no delivery path until the 30 s
  anti-entropy sweep. Two mitigations, no wire-format change:
  - The publish now queues a self-IHAVE for the attempted peers; the
  100 ms flush advertises the id to them regardless of lazy membership,
  and their IWANT pulls the cached copy (bounded at
  `MAX_IHAVE_BATCH_SIZE` outstanding entries).
  - After `2 × PER_PEER_REPUBLISH_TIMEOUT` a single-shot retry replays
  the identical serialized EAGER message through the normal
  admission/claim/bounded-send pipeline (Critical FIFO gate semantics
  intact). A second zero-delivery outcome is terminal. The retry
  EXCLUDES peers that already pulled the message via the self-IHAVE →
  IWANT path — `served` is marked only after the IWANT reply send
  succeeds, so a timed-out reply never looks like a completed pull (a
  duplicate EAGER would run the receiver's duplicate-EAGER PRUNE
  against the publisher); when every eager target has pulled, the
  retry is skipped and counted as recovered by pull. Retry outcomes
  never sample peer-suppression bookkeeping (timeouts observed by a
  retry after a known-starved window must not double-count toward
  `PEER_TIMEOUT_THRESHOLD`); only successful deliveries are recorded.
  RecoveryProbe-kind attempts claimed by the retry (a peer whose
  suppression expired during the delay) are the exception: their
  outcomes are re-booked so the probe's in-flight marker is released —
  a probe timeout re-suppresses with backoff and does not feed the
  threshold window. Bulk admissions in the retry are released via the
  same RAII guard as the primary fan-out.
  New counters on `PubSubStageStatsSnapshot`:
  `stranded_publish_ihave_queued`,
  `stranded_publishes_recovered_by_pull`,
  `stranded_publishes_recovered_by_retry`,
  `stranded_publish_retry_failed`,
  `stranded_publish_cache_miss`. They satisfy
  `ihave_queued == cache_miss + recovered_by_pull +
  recovered_by_retry + retry_failed`.

## [0.5.76] - 2026-09-06

### Added

- **Disabled-by-default Signed KV legacy compatibility (#48, ADR-013).**
  An explicit opt-in migration facility supports registered Signed KV topics
  with bounded, expiring peer/session grants, durable anti-downgrade floors,
  and guarded legacy egress. Normal publication remains v2; `RejectV1` and
  v2 payload verification remain enforced. Accepted ADR-012 is unchanged.
- **Inner V3 authentication binds topic boundaries.** The signed bytes include
  `topic_len:u16be` before the canonical topic and payload, preventing a valid
  signature from being reinterpreted across topic/payload boundaries. A paired
  consumer must produce and verify inner V3; stock legacy application acceptance
  is not established by the outer-wire compatibility tests.

### Release preparation

- Bump the workspace and internal dependency requirements to 0.5.76, including
  the compatibility lock/provenance fixtures and reproduction commands.
  Published 0.5.75 (2026-08-27) predates #48 and does not contain this facility.
  This entry prepares a future release; it does not record publication.

## [0.5.75] - 2026-08-27

### Added

- **Per-topic validation hook (storm control).** `ValidationAction`
  (`ForwardAndDeliver` / `DeliverOnly` / `Drop`) +
  `PlumtreePubSub::set_topic_validator` / `clear_topic_validator`. The
  validator runs in `handle_eager` after signature verification and
  payload-replay detection, before subscriber delivery and every
  outbound consequence. `Drop` retains the msg-id in the dedupe cache
  (PlumTree PRUNE/GRAFT coherence) and marks the payload never-serveable
  — IWANT service and anti-entropy reconciliation refuse to retransmit
  it. `DeliverOnly` keeps local delivery while withholding the eager
  forward and pending IHAVE. Metering: `validator_dropped` /
  `validator_deliver_only` (global + by-topic) in
  `PubSubStageStatsSnapshot`.

## [0.5.74] - 2026-08-24

### Added

- **Per-topic / per-kind outbound metering (x0x #380, instrumentation only — no
  behaviour change).** Before rate-capping the ~104 EAGER/s an idle daemon
  emits, we must see where the bytes go. `PubSubStageStatsSnapshot` now
  carries:
  - `outbound_by_topic`: topic → per-kind {msgs, bytes} wire-send counters
    (eager / ihave / iwant / anti_entropy), bounded at 1,024 topics — beyond
    that new topics are not tracked (aggregate kind counters remain exact).
    GRAFT/PRUNE are deliberately absent as outbound kinds: they are local
    tree transitions (already in `message_kinds`); PlumTree piggybacks tree
    repair on IHAVE/IWANT.
  - `outbound_by_kind`: aggregate msgs+bytes per wire kind.
  - `outbound_publish_origin`: EAGER publish traffic split local (publish_local)
    vs relay (forward / republish / anti-entropy serve of others' cached
    messages) — the rate-cap decision input.
  x0x `/diagnostics/gossip` passes the snapshot through automatically.

## [Unreleased]

## [0.5.73] - 2026-08-23

### Fixed

- **PubSub — outbound-budget exhaustion is local saturation, not a peer fault
  (x0x #380, round 2).** With `OUTBOUND_{CRITICAL,BEST_EFFORT}_DATA_PERMITS_PER_PEER = 1`,
  a failed per-peer `try_acquire` means the sender's single in-flight data
  permit is busy (slow transport send). It was booked as a full send-timeout
  sample: "Peer cooled after repeated PubSub outbound budget pressure"
  (2,901× per 5k log lines on a fresh 0.5.72 daemon) cooled healthy peers
  30–60 s and demoted them out of the eager mesh — the storm's remaining
  engine once phantom peers were evicted (0.5.72).

  - `record_outbound_budget_pressure_for_state` and
    `record_critical_gate_overflow_for_state` no longer create or advance any
    suppression/cooling/demotion state and no longer record timeout samples.
    They keep their counters (`outbound_budget_exhausted`, the X0X-0074d
    hard-error admission stat) and shed/queue messages exactly as before;
    the WARN lines are now debug-level saturation notes.
  - Cooling is now ONLY: per-peer send timeouts and IO errors on an
    *acquired* send. Not-connected → eviction (0.5.72) unchanged.
  - Control-send audit: `OutboundSendClass::for_op` maps only `EAGER` to
    Data; IHAVE/IWANT/ANTI_ENTROPY (and GRAFT/PRUNE, which piggyback on
    IHAVE/IWANT payloads) use the separate 2-permit control lane and never
    touch the data-permit path or the Critical FIFO gate — no starvation
    path found.
  - Tests: budget exhaustion leaves `suppressed_peers`/cooling empty and the
    peer immediately claimable while `outbound_budget_exhausted` still
    counts (new); a genuine timeout on an acquired permit still cools
    (new); the gate-overflow and duplicate-EAGER tests that *asserted*
    cooling-on-pressure were updated to the new contract with the rationale.

## [0.5.72] - 2026-08-23

### Fixed

- **PubSub — transport "peer not connected" failures evict instead of cooling
  (x0x #380).** x0x rebuilds every topic's peer set once per second from a
  snapshot of ant-quic's connected peers; under connection churn
  (generation replacements at ~800/h in the prod fleet) the snapshot is stale
  by the time PlumTree sends, and the transport answers `PeerNotFound` —
  instant and definitive. `send_to_peer_with_timeout` booked that `Err` like
  a slow peer, feeding per-peer timeout accounting → 30–60 s cooldowns →
  eager-set collapse → GRAFT/PRUNE thrash (`outbound_budget_exhausted`
  climbing ~25k/10 min on a fresh daemon).

  - `TransportError::PeerNotConnected { peer_id }` variant, emitted by
    sg's own adapter on the not-connected and failed-reconnect paths;
    `TransportError::is_peer_not_connected()` plus
    `is_peer_not_connected_error(&anyhow::Error)` classify with the
    structured variant first and a documented sentinel-text fallback
    ("peer not found" / "not connected" / "no cached address") so x0x's
    current string-wrapping binding classifies with no x0x change.
  - A classified failure now returns `PeerSendOutcome::NotConnected` and
    removes the peer from that topic's eager AND lazy sets and clears its
    cooling state — no timeout sample, no suppression, no budget pressure.
    The periodic `set_topic_peers` refresh re-adds the peer as soon as it
    is genuinely connected again.
  - New counter `peers_evicted_not_connected` on
    `PubSubStageStatsSnapshot` (x0x `/diagnostics/gossip` passes it
    through).
  - Timeouts and IO errors on a **live** connection keep the existing
    cooling behaviour unchanged.

## [0.5.68] - 2026-08-08

### Fixed

- **PubSub — zero-fanout diagnostics and cooling-floor recovery (PR #33, issue #32).**

  Two related defects in the PlumTree fan-out path are fixed:

  *Cooling-floor rescue no longer strands at zero after the floor peer
  disconnects.* The `cooling_floor_blocks_at` guard suppresses the
  lazy-→-eager transition only while a floor peer is present. When that peer
  was removed by `set_topic_peers`, `maintain_degree_at` tried to promote
  replacements but could not — cooling peers fail `can_graft_peer_at` — so
  `eager_peers` went empty permanently with no event to trigger recovery.
  `rescue_suppressed_eager_peer_if_needed_at` now chains both `eager_peers`
  and `lazy_peers` in its candidate search and promotes the winner from lazy
  to eager when needed. The selection criterion (shortest remaining cooldown,
  score as tiebreak) and the durability guarantee (rescue clears
  `suppressed_until`; peer re-cools naturally) are unchanged.

  *Fan-out outcomes are now reported with attempted vs. succeeded counts.*
  `publish_with_fanout` previously returned `attempts().len()`, which counted
  peers claimed by the FIFO gate but absent from the transport layer as
  "attempted with zero delivery." The return type is now `FanoutCounts {
  attempted, succeeded }`. `succeeded` is threaded through
  `parallel_send_to_peers` by counting `sent` completions in the non-detached
  path (detached publishes return `succeeded: 0` since outcomes are not
  observable inline). Zero-delivery diagnostics fire on `succeeded == 0`
  regardless of `attempted`, and two distinct counters distinguish the two
  failure modes: `zero_fanout_publishes` (attempted == 0; cooling floor or
  full suppression) and `zero_succeeded_publishes` (attempted > 0, succeeded
  == 0; peers present in the eager set but absent from the transport).

  Zero-fanout WARN is throttled to avoid log spam during transient
  disconnections.

## [0.5.67] - 2026-07-15

### Changed

- **PubSub — split benign "no reachable target" Critical drops out of
  `dropped_critical_hard_error`.** The hard-error counter carries a
  "must stay zero" admission contract, and downstream convergence soaks
  gate on its growth. It previously conflated genuine overload (per-peer
  Critical FIFO gate overflow — still a hard error) with a benign
  condition: a Critical *control* send (IHAVE/IWANT) finding zero
  claimable peers because every target is transport-disconnected. In a
  2-node topology with unreachable bootstrap peers the latter booked
  ~10 false "hard errors"/minute, poisoning the zero-growth gate. The
  claim path now carries per-reason skip tallies (transport-disconnected
  / cooling / budget-exhausted) out on the claims, and the single-peer
  Critical-control caller classifies a zero-attempt outcome by reason:
  exhausted control budget (or any mixed case including it) stays the
  hard error; cooling books the existing `dropped_critical_cooling`;
  transport-disconnected-only books the new
  `dropped_critical_no_target` counter ("Critical control send found no
  transport-connected target; indicates unreachable peers in the send
  set, not local overload or loss to live peers"). The new counter is
  exposed as a trailing field on `AdmissionStatsSnapshot` (the snapshot
  is serialize-only; appended at the END of the struct so serialized
  output is purely additive). Mirrors the 0.5.57 split of benign
  cooling-suppression drops into `dropped_critical_cooling`. The
  near-unreachable defensive "claimed attempt but lost permit" twin
  remains a hard error (it indicates an internal race, not an
  unreachable peer), as does FIFO gate overflow.

## [0.5.58] - 2026-05-29

### Changed

- Re-pin `ant-quic` 0.27.24 → 0.27.25 across the workspace. ant-quic 0.27.25
  adds the ACK-v2 empty-response duplicate-safe retry (an intermittent
  `invalid ACK-v2 response envelope: len=0` mid-exchange drop is now retried
  with the same request id instead of surfacing a hard `Connection` error).
  No saorsa-gossip code changes; this release re-pins and re-publishes the
  workspace against the fixed transport.

## [0.5.57] - 2026-05-29

### Changed

- **X0X-0074d — per-peer FIFO Critical send gate.** Concurrent Critical
  pub/sub sends to the same peer are now serialized through a bounded
  per-peer FIFO gate instead of hard-dropping the second one. The single
  in-flight Critical send per peer holds a `tokio::Semaphore` permit; the
  rest wait FIFO up to `OUTBOUND_CRITICAL_QUEUE_PER_PEER = 64`. Reservation
  is synchronous/non-blocking (runs under the topics lock, bounds spawned
  tasks); the FIFO wait happens inside the already-detached per-peer send
  task, so the dispatcher worker is never pinned. This drives the
  production `dropped_critical_hard_error` counter — previously non-zero and
  climbing fleet-wide after 0074c — toward zero: only genuine queue overflow
  (past the bound) now records a hard error.
- Critical Data sends no longer occupy the budget's in-flight lane; the gate
  is their sole limiter.

### Added

- **`dropped_critical_cooling`** admission counter. Critical sends skipped
  because the peer is actively cooling/suppressed (or has a recovery probe
  in flight) are now recorded here instead of being miscounted as
  `dropped_critical_hard_error`. Legitimate transient backpressure, distinct
  from the soak-blocking hard-error contract. (Additive snapshot field.)

## [0.5.56] - 2026-05-28

### Added

- **PubSubManager subscribe-readiness barrier (#21).** Downstream
  consumers can now rely on a deterministic "first message will not be
  dropped" guarantee instead of the previous "subscribe + sleep" warm-up
  pattern. ant-quic stays at 0.27.24.

## [0.5.55] - 2026-05-27

### Changed

- **X0X-0074c — dedicated per-peer Critical Data lane.** Split the single
  per-peer outbound Data permit into a dedicated Critical lane plus a
  best-effort lane shared by Normal/Bulk, so Normal/Bulk can no longer
  starve Critical DM / control-plane traffic. Release decrements the
  correct lane idempotently by slot. Validated: 164/164 pubsub tests,
  workspace clippy -D warnings + fmt clean, 4-model adversarial review
  unanimous SHIP.
- Pins ant-quic 0.27.24 (connection-level `receive_window` memory bound).

### Removed

- The inert **X0X-0074b** Bulk-evict-before-Critical-drop prototype
  (`CancellationToken`, `PeerSendOutcome::Evicted`,
  `evicted_bulk_for_critical`), now superseded by the X0X-0074c dedicated
  lane.

### Known limitation

- `dropped_critical_hard_error` is not driven to zero: a second
  *concurrent Critical send to the same peer* still hard-drops (the
  single Critical lane holds one in-flight send). Tracked as **X0X-0074d**
  (GitHub #22).

## [0.5.54] - 2026-05-26

### Changed

- Demoted per-message degradation logs to DEBUG (IWANT-for-unknown,
  per-peer X0X-0074 hard-error, per-peer send-timeout), cutting ~90% of
  WARN-level syslog volume under severe cross-region degradation. Gate
  counters and aggregated WARNs are preserved. See pubsub commit 59153b1.
  162/162 pubsub tests, fmt + clippy clean.

## [0.5.53] - 2026-05-25

### Changed

- **PubSub fan-out detach + `peek_message_kind`.** Validated by a
  6h / 12-window VPS soak: scenario `drop_full=0` in all windows across
  36.3M dispatched messages (vs the 27,560-drop incident that motivated
  the fix); dispatcher adaptive-rate policy OK. See x0x ADR 0010 and
  `docs/design/pubsub-fanout-backpressure.md`.

## [0.5.52] - 2026-05-23

### Fixed

- Clawpatch auto-review fixes (6h x0x soak GO). Re-pins ant-quic to the
  freshly-published 0.27.23. Patch release.

## [0.5.51] - 2026-05-16

Four review-driven correctness fixes shipped as PRs #16–#19 against the
open issue backlog (#14, #9, #15, #13).

### Fixed

- **#14** — `UdpTransportAdapter::close()` (both `GossipTransport` and
  legacy `TransportAdapter` impls) now iterates `Node::connected_peers()`
  and calls `Node::disconnect()` for every live ant-quic connection
  before clearing local tracking, instead of only emptying the lazy
  adapter map. Fixes graceful shutdown.
- **#9** — `SwimDetector` background tasks (probe, probe-timeout,
  suspect-timeout) use `tokio::time::interval_at(now + period, period)`
  so the first tick fires after one full period, closing a `handle_ack`
  proptest race.
- **#15** — `GossipRuntimeBuilder::build()` enforces identity / transport
  peer-id coherence (creates transport from identity keypair when only
  identity is given; errors clearly on transport-only or on peer-id
  mismatch), closing the silent "Peer not connected" footgun.

### Added

- **#13** — Layer 2 privacy: `LogPeerId` / `LogTopicId` newtypes in
  `saorsa-gossip-types` (per-process random salt + BLAKE3 keyed hash).
  Migrated all PII-bearing `warn!` / `error!` callsites across pubsub,
  membership, presence, transport, runtime, crdt-sync, and coordinator.
  616/616 workspace tests pass; clippy and fmt clean.

## [0.5.50] - 2026-05-15

### Added

- **X0X-0071** — libp2p-style P1–P7 peer-scoring engine, topic-scoped by
  `(TopicId, PeerId)` and wired into the production `handle_eager` path so
  `PubSubStageStatsSnapshot.peer_scores_v2` is populated from real EAGER
  traffic. Telemetry-only — threshold enforcement is X0X-0071b. (PR #6,
  commit 3aeea04)

### Changed

- May 2026 coverage gains across runtime / rendezvous / coordinator
  (runtime 43% → 95.26%; rendezvous 94.37%) — purely test-additive.
- main hygiene: rendezvous clippy `inconsistent_digit_grouping`, runtime
  `clippy::len_zero`, two broken intra-doc links, regenerated
  workspace-hack. (PR #8, commit 30caeb5)

### Known

- `membership::pending_probes_cleared_on_ack` proptest is intermittent
  (issue #9, pre-dates this release; fixed in 0.5.51).

## [0.5.49] - 2026-05-13

Reviewer round 3 corrections to X0X-0074 admission control. Three of
four findings affected saorsa-gossip; one (topic classifier) belongs to
the x0x consumer.

### Fixed (reviewer round 3 findings 2026-05-13)

- **P1.2 — IHAVE flush and anti-entropy bypass admission.** Background
  protocol traffic (`spawn_ihave_flusher`, `spawn_anti_entropy_task`)
  called `claim_topic_send_attempts_for_state` directly without
  routing peers through the admission gate. Bulk-classified topics
  could push anti-entropy into the per-peer pipeline under pressure,
  undercutting the X0X-0074 mechanism's stated purpose. Now both
  background paths route through a new free-function helper
  `filter_peers_through_admission_in_state` that reuses the same
  decision logic as `parallel_send_to_peers` and tracks the admitted
  Bulk set for explicit release at end-of-iteration.
- **P2.2 — Bulk depth leaked on future cancellation in
  parallel_send_to_peers.** The fanout path released Bulk admissions
  via an explicit call at function end. If the future was dropped /
  cancelled between admission increment (in
  `filter_peers_through_admission`) and the explicit release at
  function end, per-peer depth leaked permanently, causing false
  `BulkBackpressure` until the daemon restarted. Replaced the manual
  release with a `BulkAdmissionSetGuard` RAII that releases on drop —
  same pattern `send_to_peer_bounded` already used via
  `BulkAdmissionGuard`. Now uniformly covers no-claim, partial-claim,
  send-task panic, AND future-cancellation paths.

### Added

- `filter_peers_through_admission_in_state` — free-function admission
  filter usable from background tasks that already hold a
  `&TopicState` reference under a `topics.write()` guard. Returns
  `(admitted, bulk_admitted)`.
- `release_bulk_admissions_free` — companion that decrements the
  per-peer Bulk depth for a list of peers.
- `BulkAdmissionSetGuard` — RAII variant of `BulkAdmissionGuard` for
  the publish-fanout admitted-set.
- `HyParViewMembership::swim_arc()` — clones the shared
  `Arc<SwimDetector<T>>` for downstream consumers that need
  `Arc<dyn PeerHealthOracle>`. Pairs with the existing `swim() ->
  &SwimDetector<T>` accessor; the detector keeps a single
  authoritative state regardless of how many shared references exist.
  Underlying `swim: SwimDetector<T>` field is now
  `swim: Arc<SwimDetector<T>>` (private implementation detail).

### Validation

- cargo fmt --all -- --check: clean
- cargo clippy --all-features --all-targets -- -D warnings: clean
- cargo nextest run --workspace: 522/522 pass

### Notes (round 3, P2.1 lives in x0x)

x0x's topic classifier omitted `x0x.directory.*` shard topics
(production constants in `src/groups/discovery.rs:9`, published from
`src/bin/x0xd.rs:5597`, `:5856`, `:5996`). Those default to Normal
admission today; the fix lands in x0x 0.19.44 alongside the
saorsa-gossip 0.5.49 dep bump.

### Notes (round 3, P1.1 lives in x0x)

x0x's `PubSubManager::new` did not wire the SWIM `PeerHealthOracle`
into `PlumtreePubSub::with_health_oracle`, leaving the peer-health
snapshot empty so X0X-0073b's Suspect/Dead cooling branches and
X0X-0074's Suspect/Dead admission drops never engaged in x0x
production. The Arc-friendly accessor added in this release
(`swim_arc()`) is the cross-crate piece; the wiring change lands in
x0x 0.19.44.

## [0.5.48] - 2026-05-12

Documentation-only correction over 0.5.47. No behavioural changes.
Same admission/cooling semantics as 0.5.47 — this release simply makes
the source-level docs match what's implemented so downstream readers
aren't misled.

### Fixed (reviewer round 2 findings 2026-05-12)

- **P3 doc drift in `crates/pubsub/src/admission.rs` module docstring.**
  The module-level decision matrix still said:
  - "Critical → always admit. Bulk admissions are evicted first to
    make room" — but 0.5.47 records a hard-error counter instead;
    Bulk eviction is not implemented.
  - "Normal → admit unless H = Dead. Suspect and cooled peers still
    receive Normal admissions" — but 0.5.47 drops Normal on Suspect
    too, per the X0X-0074 ticket.

  Updated to accurately describe the as-implemented decision matrix
  and called out the unimplemented "Bulk-evict-before-Critical-drop"
  contract as a known MVP limitation tracked by **X0X-0074b**
  (filed in this cycle).

### Known limitation (logged for X0X-0074b)

The original X0X-0074 ticket text described Critical's contract as
"always admitted, bounded queue with bounded wait (then drop oldest
Bulk before dropping any Critical)". As of 0.5.48, the MVP records a
`dropped_critical_hard_error` counter when a Critical admission fails
to claim an outbound budget permit, but does not actively evict an
in-flight Bulk send to make room. Reaching the full contract
requires either an explicit per-peer priority queue (replacing the
permit/slack model) or transport-layer cancellation of Bulk sends.
The soak gate interpretation today is "non-zero counter = soak
blocked", not "Critical succeeded under pressure". X0X-0074b owns
the full eviction-before-drop contract.

## [0.5.47] - 2026-05-12

Reviewer-driven corrections to 0.5.46. **0.5.46 is yanked** — it shipped
with four bugs (3 P1 + 1 P2) that this release fixes. Use 0.5.47 instead.

### Fixed (reviewer findings 2026-05-12)

- **P1.1 — Critical traffic silently skippable after admission.**
  `AdmissionControl::admit` correctly returned `Admit` for Critical,
  but the downstream `claim_topic_send_attempts` could still return
  no permit (outbound budget exhausted). The previous code just
  short-circuited without recording the hard error. 0.5.47:
  - `parallel_send_to_peers` and `send_to_peer_bounded` count
    `admitted - attempts_count` Critical claim failures as
    `dropped_critical_hard_error` and emit a `warn!` log.
  - New `AdmissionStats::record_critical_hard_error()` is the public
    counter accessor.
  - Regression test:
    `admission_records_critical_hard_error_when_outbound_budget_exhausted`.
- **P1.2 — Production topic names did not match the classifier.**
  DM uses `x0x/dm/v1/bus` (slash style); the prior classifier had
  `x0x.dm.` (dot style), routing DM to Normal in production. Same
  for release manifests (`x0x/release`) and DM capability adverts
  (`x0x/caps/v1`). 0.5.47 adds the slash-style prefixes to the
  classifier and seeds them in `register_x0x_topic_priorities`.
  Tests now assert the actual production topic strings from
  `src/dm_inbox.rs`, `src/upgrade/manifest.rs`, and
  `src/dm_capability.rs` classify correctly.
- **P1.3 — Bulk admission reservations could leak.**
  `filter_peers_through_admission` incremented per-peer Bulk depth,
  but the release path iterated `claims.attempts()` AFTER it became
  empty — the loop was a no-op so depth monotonically leaked,
  eventually starving peers of future Bulk admissions with false
  `BulkBackpressure`. Partial claim failures also only released
  sent/timed-out attempts. 0.5.47:
  - `parallel_send_to_peers` snapshots the Bulk-admitted peer set up
    front and releases it via `release_bulk_admissions(&bulk_admitted)`
    exactly once at function exit. Covers no-claim, partial-claim,
    panic, and normal completion paths uniformly.
  - `send_to_peer_bounded` uses a `BulkAdmissionGuard` RAII helper
    so the release happens on drop regardless of early-return path.
  - Regression test:
    `admission_bulk_depth_releases_after_each_publish` (5 publishes
    to same peer; per-peer Bulk depth must remain 0).
- **P2 — Normal admission contradicted the ticket.**
  The X0X-0074 ticket says Normal is "admitted unless peer is under
  suspicion or peer score below threshold". 0.5.46 dropped only on
  Dead. 0.5.47 drops on Suspect too, recording into the new
  `dropped_normal_peer_suspect` counter. The score-threshold check
  is deferred until X0X-0071 lands and a score is plumbed through.
  The `normal_drops_only_when_peer_is_dead` test was renamed to
  `normal_drops_under_suspicion_and_when_dead` and updated.

### Updated decision matrix

| Topic | Health | Cooled | Decision |
|---|---|---|---|
| Critical | * | * | Admit (drop = hard error in counter) |
| Normal | Dead | * | Drop / `PeerDead` |
| Normal | **Suspect** | * | **Drop / `PeerSuspect`** (changed in 0.5.47) |
| Normal | Alive/None | * | Admit |
| Bulk | Dead | * | Drop / `PeerDead` |
| Bulk | Suspect | * | Drop / `PeerSuspect` |
| Bulk | Alive | cooled | Drop / `PeerCooled` |
| Bulk | Alive | not cooled, queue ≥ slack | Drop / `BulkBackpressure` |
| Bulk | Alive | not cooled, queue < slack | Admit |

### Tests

- 522/522 workspace tests pass (10 added since 0.5.45: 2 publish-path
  integration + 2 admission integration tests landed in 0.5.46, 2
  Bulk-depth + Critical-hard-error regression tests added in 0.5.47).
- fmt + clippy `-D warnings` clean.

## [0.5.46] - 2026-05-12 [YANKED]

**Yanked 2026-05-12** — shipped with four bugs (3 P1 + 1 P2) found in
external review. Use 0.5.47 instead.

Bundles two pieces of SOTA-Borrow Phase 2 — X0X-0073b (cooling-decision
integration on top of the X0X-0073 primitives + X0X-0069 oracle bridge)
and X0X-0074 (substrate-level admission control with topic priority).
Both pieces compose: admission relieves pressure before it enters the
per-peer pipeline; cooling handles peers that still time out at the
reduced load.

### Added (X0X-0074 admission control)

- `saorsa_gossip_types::TopicPriority` — `Bulk` / `Normal` / `Critical`
  enum. Defaults to `Normal` for unregistered topics.
- `saorsa_gossip_types::AdmissionDecision` — `Admit` / `Drop { reason }`.
- `saorsa_gossip_types::AdmissionDropReason` — `PeerDead` / `PeerSuspect` /
  `BulkBackpressure` / `PeerCooled`.
- `saorsa_gossip_pubsub::admission` module:
  - `AdmissionControl` — engine. `admit(topic, peer, health,
    is_peer_cooled)` returns the decision. Atomic counters update on
    every call.
  - `TopicPriorityRegistry` — `register(topic, priority)` +
    `priority_for(topic)`. Applications seed at startup.
  - `AdmissionConfig` — defaults `per_peer_bulk_slack_threshold = 64`
    (calibrated against the 4 h soak window-3 inflection), Critical
    queue cap 256 (telemetry only).
  - `AdmissionStats` + `AdmissionStatsSnapshot` — per-(priority, reason)
    atomic counters. `dropped_critical_hard_error` must remain zero in
    production; non-zero is a soak-blocking violation.
- `PlumtreePubSub::admission()` accessor returns the engine for
  application-side topic priority registration.
- `PlumtreePubSub::with_admission(admission)` builder for tests / custom
  configurations.
- `PubSubStageStatsSnapshot.admission` aggregated counters + per-peer
  bulk-queue depths populated in
  `admission_state_by_peer.priority_queue_depths`.

### Added (X0X-0073b cooling-decision integration)

Already landed on main as a276ab4; bundled into this release:
- 1 s background `spawn_peer_health_snapshot_refresher` populates a
  local `peer_health_snapshot` from `oracle.health_of(peer).await`.
  Hot path consumes the snapshot synchronously — no async-under-lock.
- `record_send_timeout_inner_at` branches on the snapshot:
  - `PeerHealth::Dead` → `escalate_on_dead` = 2× immediate
  - `PeerHealth::Suspect` at threshold → hold cooling, spawn indirect
    probe, no suppression event
  - `PeerHealth::Alive` / `None` → `next_cooldown` adaptive escalation
- Success path: `rtt_tracker.record(peer, observed)` on every bundle
  success; `decay_on_success` decays cooldown while retaining
  `last_suppressed_at` so the next escalation builds from the decayed
  value.
- `with_health_oracle` API change (`self` → `Self`): now consumes self
  and spawns the refresher task.

### Behaviour summary

| Topic | Health | Cooled | Decision |
|---|---|---|---|
| Critical | * | * | Admit (dropping Critical is a hard error) |
| Normal | Dead | * | Drop / `PeerDead` |
| Normal | Alive/Suspect/None | * | Admit |
| Bulk | Dead | * | Drop / `PeerDead` |
| Bulk | Suspect | * | Drop / `PeerSuspect` |
| Bulk | Alive | cooled | Drop / `PeerCooled` |
| Bulk | Alive | not cooled, queue ≥ slack | Drop / `BulkBackpressure` |
| Bulk | Alive | not cooled, queue < slack | Admit |

### Integration points

- `parallel_send_to_peers` (publish fan-out): filters peers through
  admission before claiming attempts. Bulk admissions release after
  per-peer task completion. Single `topics.read()` batches the cooled
  lookup for the whole peer list.
- `send_to_peer_bounded` (single-peer sends — IWANT, recovery probes,
  etc.): admission gate before claiming, release on completion for
  Bulk.
- Telemetry surfaces via `PubSubStageStatsSnapshot.admission` and
  per-peer depths in `admission_state_by_peer.priority_queue_depths`.

### Tests

- `saorsa-gossip-types`: 3 new tests for ordering / labels / drop-reason
  variants. 29/29 pass.
- `saorsa-gossip-pubsub::admission`: 7 unit tests covering critical-
  always-admit / normal-only-drops-on-dead / bulk-rules / backpressure /
  per-peer-snapshot / registry-overwrite / unregistered-defaults-normal.
- `saorsa-gossip-pubsub::tests::admission_*`: 2 async integration tests
  exercising the publish path with seeded health snapshots:
  `admission_drops_bulk_send_to_suspect_peer_and_records_counter`
  (Bulk + Suspect → Drop, transport never touched, counter +1) and
  `admission_admits_critical_send_even_when_peer_dead` (Critical
  bypasses health, counter zero on hard-error). Both run in <30 ms —
  the admission gate avoids the 2.5 s per-peer transport timeout.
- 520/520 workspace tests pass; fmt + clippy `-D warnings` clean.

### Notes

- This is the release that gates the 4 h Phase A soak validating the
  original X0X-0073 acceptance (≥ 5× cooling event reduction, no peer
  > 30 s continuously cooled, Phase A ≥ 98 %).
- X0X-0071 (P1-P7 peer scoring) is now functionally unblocked.

## [0.5.45] - 2026-05-12

X0X-0075 Part A — per-topic and per-peer suppression diagnostics
shipped with ant-quic 0.27.22 pin (X0X-0075 Part B's
`ConnectionTransportStats` becomes consumable by downstream x0x).

### Why

Reviewer (2026-05-12): "the current timeline counts suppression, but
we need to know whether the suppressed topics are release, identity,
discovery, DM inbox, group cards, or test discovery." Without that,
admission-control tuning (X0X-0074) and cooling-decision integration
(X0X-0073b) cannot be validated — the visibility is the gate.

### Added

- `PubSubStageStatsSnapshot` gains three new fields:
  - `suppressed_peers_by_topic: BTreeMap<String, Vec<String>>` —
    which peers cool on which topic, deduplicated + sorted per topic.
  - `peer_scores_by_topic: BTreeMap<String, BTreeMap<String,
    PeerScoreBreakdownSnapshot>>` — per-(topic, peer) score components
    + active cooling state cross-reference.
  - `admission_state_by_peer: BTreeMap<String, AdmissionStateSnapshot>`
    — peer-indexed admission state inferred from active cooling.
    `priority_queue_depths` reserved for X0X-0074.
- `PeerScoreBreakdownSnapshot` — role, score, send_health,
  outbound_send_timeouts, cooling_events, eager_eligible, plus
  optional suppression_state, recent_timeout_count, cooldown_ms,
  last_cool_at_unix_ms when the peer is currently cooled.
- `AdmissionStateSnapshot` — state (cooled / recovery_probe /
  recovery_ready / alive), suppressed_topics_count,
  cooled_topics_count, recovery_probe_topics_count,
  recovery_ready_topics_count, priority_queue_depths (empty until
  X0X-0074).
- `SuppressedPeerSnapshot.last_suppressed_unix_ms` — wall-clock Unix
  millisecond when the (peer, topic) entered suppression or
  recovery-probe state. Persisted in `SuppressedPeerState`; updated
  by both `record_suppression` and `record_recovery_probe`.
- Three builder functions on `PlumtreePubSub`:
  `build_suppressed_peers_by_topic`,
  `build_peer_scores_by_topic`,
  `build_admission_state_by_peer`. Called inside
  `pubsub_stage_stats_snapshot` after the flat snapshots are
  built so the topic-indexed views are consistent with the legacy
  fields they derive from.
- 2 new unit tests:
  `diagnostics_group_suppression_by_topic_and_peer_admission_state`
  and `diagnostics_peer_scores_by_topic_include_active_cooling_breakdown`.

### Changed

- Workspace `ant-quic` dependency bumped 0.27.15 → 0.27.22 to bring
  the X0X-0075 Part B `ConnectionTransportStats` surface and a
  number of intervening fixes since 0.27.15:
  - 0.27.16-0.27.20: X0X-0062 cancellation-safe direct-DM ACK loop
  - 0.27.21: caller-supplied ACK-v2 request id (X0X-0066 enablement)
  - 0.27.22: X0X-0075 Part B `ConnectionTransportStats`
- No behavioural change in saorsa-gossip from the ant-quic bump itself
  — only the new surface (consumable by downstream x0x).

### Notes

- The cooling-decision integration that consumes these diagnostics
  ships as X0X-0073b / X0X-0069b (next saorsa-gossip release).
- Admission control (X0X-0074) is now functionally unblocked — its
  only blocker was the visibility this release provides.

## [0.5.44] - 2026-05-12

X0X-0073 (MVP, v2) — reviewer-driven corrections to the 0.5.43
adaptive cooling primitives. Same scope (primitives only;
cooling-decision integration still ships as X0X-0073b), but the
semantics now match the X0X-0073 ticket text.

### Why

0.5.43 shipped a mean EWMA where the ticket asks for "p95 via EWMA
(N=32 samples)", and was missing the libp2p-style 0.97/sec success
decay. External review (2026-05-12) flagged five P1/P2 issues; 0.5.44
addresses all of them before any downstream consumer wires the
primitives up.

### Fixed (reviewer findings)

- **p95 vs mean EWMA**: `PerPeerRttTracker` now keeps a 32-sample
  ring buffer per peer and computes p95 on demand. The EWMA is
  retained as a separate diagnostic (`ewma_ms`); the timeout
  calculation reads p95 (`p95_ms`) only. This matches the ticket's
  stated semantics and captures the tail behaviour the multiplier
  is intended to absorb.
- **`adaptive_timeout` ceiling-after-floor**: a `legacy_floor`
  larger than `PER_PEER_TIMEOUT_CEILING` is now capped at the
  ceiling instead of being returned verbatim. The advertised 10 s
  upper bound is now enforced on every code path.
- **Cooldown success decay**: new
  `AdaptiveCoolingConfig::decay_on_success(current, elapsed)` applies
  libp2p's 0.97/sec exponential decay toward `self.initial`. Exposes
  `ADAPTIVE_COOLDOWN_DECAY_PER_SEC = 0.97`.
- **Escalation factor clamp**: `escalation_factor` is now private;
  `with_escalation_factor(0)` is clamped to 1 so a misconfiguration
  cannot produce a zero cooldown after the first event.
- **`PlumtreePubSub::with_health_oracle` doc**: trimmed to describe
  the bridge surface actually wired in 0.5.42–0.5.44 (oracle
  installed, `peer_health` + `request_indirect_probe` consult it;
  cooling-decision path does NOT yet read the oracle). The
  Suspect-grace / Dead-escalation behaviour the prior doc claimed
  ships as X0X-0069b.

### Added

- `PerPeerRttTracker::p95_ms(peer)` — sliding-window p95 in ms.
- `AdaptiveCoolingConfig::decay_on_success(current, elapsed)` —
  0.97/sec decay toward `self.initial`.
- `AdaptiveCoolingConfig::escalate_on_dead(current)` — immediate 2×
  cooldown escalation when SWIM returns `Dead` (used by X0X-0069b).
- `AdaptiveCoolingConfig::with_escalation_factor(factor)` — builder
  that clamps to ≥ 1.
- `ADAPTIVE_COOLDOWN_DECAY_PER_SEC` constant.
- 8 new unit tests covering p95 vs mean, ring eviction of stale
  outliers, ceiling-vs-oversize-floor, decay-on-success at floor /
  proportional / long-elapsed / never-below-floor, Dead escalation
  doubling / zero-base / cap, escalation-factor zero-clamp.

### Notes

- API-only changes; no behavioural integration yet. Downstream
  X0X-0069b will wire the new helpers into
  `record_send_timeout_at`'s threshold-crossing path under
  background snapshot of the SWIM oracle (no async-under-hot-lock).
- The X0X-0073 ticket's behaviour + 4 h soak acceptance criteria
  remain unmet by this MVP — they belong to X0X-0073b/0069b which
  integrate these primitives into the cooling path. The X0X-0073
  ticket state reflects MVP-shipped, not done-against-original-
  acceptance.

## [0.5.43] - 2026-05-12

X0X-0073 (MVP) — adaptive cooling primitives. Layer 2 of x0x's
SOTA-Borrow Phase 2 fleet-survival portfolio.

### Why

The legacy cooling values (`PER_PEER_REPUBLISH_TIMEOUT = 2500ms`,
`PEER_SUPPRESSION_COOLDOWN = 120000ms`, `PEER_SUPPRESSION_BACKOFF_MAX
= 1800000ms`) were calibrated for intra-region paths. Cross-Pacific
paths (helsinki ↔ singapore/sydney, ~280 ms one-way) routinely exceed
2.5 s under fanout_burst load. The 120 s initial cooldown is too
long for transient WAN slowness, and 30 min escalation max is
draconian for what's often a passing congestion bump.

X0X-0073 ships **per-peer adaptive primitives** so downstream
consumers (X0X-0069b cooling-decision integration, X0X-0071 P1-P7
scoring) can read calibrated per-peer values instead of fleet-wide
constants. This release ships the primitives + thresholds; the actual
consumption in pub-sub's cooling decision path lands as X0X-0073b
follow-up (same MVP pattern as X0X-0069 → X0X-0069b).

### Added

- New `saorsa_gossip_pubsub::timing` module:
  - `PerPeerRttTracker` — per-peer EWMA of observed send durations
    (alpha 0.20, ~5-sample convergence). `record(peer, observed)`
    adds a sample, `ewma_ms(peer)` reads the current EWMA,
    `adaptive_timeout(peer, legacy_floor)` returns `max(2.5 × ewma,
    PER_PEER_TIMEOUT_FLOOR)` capped at `PER_PEER_TIMEOUT_CEILING`.
  - `AdaptiveCoolingConfig` — replaces fixed cooldown constants.
    Defaults: initial = 30 s (was 120 s), max = 300 s (was 1800 s),
    escalation factor = 2× per consecutive cool. `with_initial` /
    `with_max` builder for tests + tuning.
  - Constants: `ADAPTIVE_COOLDOWN_INITIAL = 30s`,
    `ADAPTIVE_COOLDOWN_MAX = 300s`, `PER_PEER_TIMEOUT_FLOOR = 1500ms`,
    `PER_PEER_TIMEOUT_CEILING = 10s`, `PER_PEER_TIMEOUT_MULTIPLIER
    = 2.5`, `PER_PEER_RTT_EWMA_ALPHA = 0.20`,
    `PER_PEER_RTT_SAMPLE_CAP = 32`.
- 12 new unit tests in `timing::tests` covering EWMA convergence,
  sample-count cap, adaptive-timeout floor / ceiling / cold-start,
  cooldown escalation + cap + overflow safety.

### Scope notes

This is the **MVP** for X0X-0073. The primitives ship now so X0X-0069b
(cooling-decision integration) and X0X-0071 (P1-P7 scoring) unblock
immediately. The actual consumption of these primitives inside
`PeerCoolingState::next_cooldown` and the `record_send_timeout_at`
path lands as X0X-0073b once a downstream ticket needs the integrated
behaviour. Cooling behaviour for callers that don't opt in is
unchanged.

### Reference

- Reference: x0x ticket X0X-0073
- SOTA reference: libp2p gossipsub v1.1 (1-minute recommended
  backoff, 0.97/sec decay)
- See x0x `docs/design/sota-borrow-phase-2-fleet-survival.md` for the
  portfolio context

## [0.5.42] - 2026-05-12

X0X-0069 (MVP) — SWIM peer-health oracle bridge between the membership
crate's `SwimDetector` and the pub-sub crate's per-topic cooling
decisions. Layer 3 of x0x's SOTA-Borrow Phase 2 fleet-survival
portfolio.

### Why

Pub-sub's per-topic cooling (saorsa-gossip-pubsub 0.5.36+'s
`PeerCoolingState`) currently treats every per-peer timeout as evidence
the peer is failing, with no awareness of global SWIM membership state.
A cross-region peer transiently slow under load gets cooled for the full
`PEER_SUPPRESSION_COOLDOWN` (2 minutes), even when the membership
crate's `SwimDetector` already knows the peer is responsive on other
paths. Lifeguard (Dadgar/Hendrickson 2018) reference: SWIM Suspicion
prevents false-positive failure marks under sustained packet loss
(12 vs 2 stable members in their experiments).

This release ships the **bridge surface** so downstream cooling
decisions can consult SWIM. The actual threshold-decision integration
(use the bridge to hold cooling on Suspect peers, escalate on Dead
peers) is filed as X0X-0069b follow-up, intentionally scoped out so
this release does not change cooling behaviour for callers that don't
opt in.

### Added

- `saorsa_gossip_types::PeerHealth` enum (`Alive` / `Suspect` / `Dead`)
  maps SWIM states onto pub-sub's vocabulary without exposing the
  membership crate's internal `SwimPeerEntry`.
- `saorsa_gossip_types::PeerHealthOracle` async trait — minimal
  read-only surface (`health_of`, `request_indirect_probe`) for the
  cross-crate bridge.
- `impl<T: GossipTransport + 'static> PeerHealthOracle for SwimDetector<T>`
  in `saorsa-gossip-membership` — maps `PeerState` →`PeerHealth`,
  delegates indirect-probe requests to the existing
  `SwimDetector::request_indirect_probes` async path.
- `PlumtreePubSub::with_health_oracle(oracle)` builder method that
  installs the oracle on the pub-sub instance.
- `PlumtreePubSub::peer_health(peer)` — async accessor exposing the
  oracle verdict per peer; downstream tickets (X0X-0073 adaptive
  cooling, X0X-0071 P1-P7 scoring, X0X-0074 admission control) read
  via this single bridge surface.
- `PlumtreePubSub::request_indirect_probe(target)` — best-effort
  nudge for SWIM to issue indirect probes, called by accumulating-
  timeout paths to keep oracle signal fresh.
- `GossipRuntimeBuilder::peer_health_oracle(oracle)` wires the oracle
  through the runtime so the pub-sub instance picks it up
  automatically; if the runtime owns its own `SwimDetector`, wiring
  is one builder call.
- New tests in `crates/pubsub`:
  - `peer_health_oracle_unwired_returns_none`
  - `peer_health_oracle_returns_swim_state_when_wired`
  - `request_indirect_probe_forwards_to_oracle`

### Scope notes

This is the **MVP** for X0X-0069. The bridge plumbing ships now so
downstream tickets unblock immediately. The actual cooling-decision
integration (consult oracle in `record_send_timeout_at` threshold-
crossing, hold cooling for `Suspect`, escalate for `Dead`) lands as
X0X-0069b once a downstream consumer needs it.

### Reference

- Reference: x0x ticket X0X-0069
- SOTA reference: SWIM paper (Das/Gupta/Motivala 2002), Lifeguard
  extensions (Dadgar/Hendrickson 2018)
- See x0x `docs/design/sota-borrow-phase-2-fleet-survival.md` for
  the portfolio context

## [0.5.41] - 2026-05-12

X0X-0068 — Bounded discovery cache by age + bytes, with per-topic telemetry.
Layer 1 of the SOTA-Borrow Phase 2 fleet-survival portfolio (see x0x
`docs/design/sota-borrow-phase-2-fleet-survival.md`).

### Why

The 2026-05-12 4h cert soak on x0x's 6-node bootstrap mesh showed the
classic "load grows with state" pattern: `continuous_max_pp_to` climbed
0→1835 across 6 windows, and `recv_pump.dropped_full` ticked > 0 at
window 11. saorsa-gossip's per-topic message cache was bounded by count
(`MAX_CACHE_SIZE = 2_048`) but not by bytes or age. With 11-16 KB group
cards on `x0x.discovery.groups`, worst-case per-topic state is ≈32 MB
before signature overhead; multiplied across active topics, ≈100 MB+
state per anti-entropy reconciliation cycle. Cross-Pacific paths
(helsinki↔singapore, helsinki↔sydney) can't sustain that bandwidth and
cool repeatedly.

### Added

- `BoundedMessageCache` replaces the bare `LruCache` for per-topic
  message storage. Bounds applied in priority order:
  1. **Age cap** — `MAX_CACHE_AGE_SECS = 60`. Entries older than this
     are evicted on every cache touch.
  2. **Bytes cap** — `MAX_CACHE_BYTES_PER_TOPIC = 16 MB`. LRU eviction
     when the per-topic byte total would exceed the cap (with
     `MESSAGE_CRYPTO_OVERHEAD_BYTES = 5_500` + `MESSAGE_HEADER_OVERHEAD_BYTES
     = 256` factored into the byte estimate).
  3. **Count cap** — existing `MAX_CACHE_SIZE = 2_048` retained as the
     hard upper bound.
- `CacheStatsSnapshot { msg_count, total_bytes, oldest_age_secs,
  evicted_by_age, evicted_by_bytes, evicted_by_count }` exposed per
  topic via `TopicCacheStatsSnapshot { topic, cache }`.
- `PubSubStats.topic_caches: Vec<TopicCacheStatsSnapshot>` lets
  consumers see the caps engaging in production.
- `PubSubCacheConfig { max_messages_per_topic, max_bytes_per_topic,
  max_age }` — operator-tunable. `GossipRuntimeConfig::pubsub_cache`
  + `GossipRuntimeConfig::pubsub_cache(...)` builder method wire it
  through.
- `PlumtreePubSub::new_with_cache_config` /
  `::new_with_task_control_and_cache_config` constructors that take
  `PubSubCacheConfig`. The existing zero-argument constructor remains
  backwards compatible (uses `PubSubCacheConfig::default()`).
- New tests in `crates/pubsub`:
  - `bounded_cache_evicts_by_age`
  - `bounded_cache_evicts_by_bytes_under_pressure`
  - `bounded_cache_evicts_by_count_hard_cap`
  - `bounded_cache_age_takes_precedence_over_bytes`
  - `bounded_cache_eviction_counters_track_correctly`
  - `bounded_cache_get_prunes_expired`
  - `bounded_cache_simulated_load_stays_within_caps`

### Reference

- Reference: x0x ticket X0X-0068
- SOTA reference: High-Scalability gossip protocol guide
- Hunt 12f forecast (§147 in x0x `docs/design/hunt-12f-stale-release-fast-drop.md`)

## [0.5.36] - 2026-05-07

Workspace lockstep bump consuming ant-quic 0.27.12 (X0X-0037 — duplicate-safe
ACK-v2 timeout retry: B3 envelope with request_id + receiver dedupe cache +
sender single retry). No source changes in saorsa-gossip itself.

### Changed

- **`Cargo.toml`** workspace dependency: `ant-quic = "0.27.11"` → `"0.27.12"`.
- **Workspace version**: 0.5.35 → 0.5.36 across every crate.

### Verified

- `cargo fmt --all -- --check` clean.
- `cargo clippy --all-features --all-targets -- -D warnings` clean.
- `cargo test --all-features --workspace --lib` — full workspace passes.

## [0.5.35] - 2026-05-07

Workspace lockstep bump consuming ant-quic 0.27.11 (X0X-0036 part 2 —
ACK-v2 priority + per-stage diagnostics + 500 ms receiver-side bounded
response write timeout). No source changes in saorsa-gossip itself.

### Changed

- **`Cargo.toml`** workspace dependency: `ant-quic = "0.27.10"` → `"0.27.11"`.
- **Workspace version**: 0.5.34 → 0.5.35 across every crate.

### Verified

- `cargo fmt --all -- --check` clean.
- `cargo clippy --all-features --all-targets -- -D warnings` clean.
- `cargo test --all-features --workspace --lib` — full workspace passes.

## [0.5.34] - 2026-05-07

Workspace lockstep bump consuming ant-quic 0.27.10 (X0X-0036 part 1 —
probe scavenger priority + single-flight + global cap). No source
changes in saorsa-gossip itself.

### Changed

- **`Cargo.toml`** workspace dependency: `ant-quic = "0.27.9"` → `"0.27.10"`.
- **Workspace version**: 0.5.33 → 0.5.34 across every crate.

### Verified

- `cargo fmt --all -- --check` clean.
- `cargo clippy --all-features --all-targets -- -D warnings` clean.
- `cargo test --all-features --workspace --lib` — full workspace passes.

## [0.5.33] - 2026-05-07

Workspace lockstep bump consuming ant-quic 0.27.9 (X0X-0035 fix —
ACK-v2 / relay-CONNECT-UDP bidi accept-race resolved via prefix-peek
demux). No source changes in saorsa-gossip itself.

### Changed

- **`Cargo.toml`** workspace dependency: `ant-quic = "0.27.8"` → `"0.27.9"`.
- **Workspace version**: 0.5.32 → 0.5.33 across every crate.

### Verified

- `cargo fmt --all -- --check` clean.
- `cargo clippy --all-features --all-targets -- -D warnings` clean.
- `cargo test --all-features --workspace --lib` — full workspace passes.

## [0.5.32] - 2026-05-07

Workspace lockstep bump consuming ant-quic 0.27.8 (X0X-0034 fix — bidi ACK
protocol + supersede-race grace window). No source changes in saorsa-gossip
itself; this is purely a transport-layer pin update so downstream consumers
(x0x) can pull a single coordinated upstream version.

### Changed

- **`Cargo.toml`** workspace dependency: `ant-quic = "0.27.5"` → `"0.27.8"`.
  All 11 saorsa-gossip-* crates inherit via `workspace = true`.
- **Workspace version**: 0.5.31 → 0.5.32 across every crate.

### Verified

- `cargo fmt --all -- --check` clean.
- `cargo clippy --all-features --all-targets -- -D warnings` clean.
- `cargo nextest run --all-features` — full workspace passes.

## [0.5.30] - 2026-05-03

### Changed

- PlumTree topic-peer refresh now admits newly connected peers as LAZY first,
  then uses score-aware mesh maintenance to fill only the bounded EAGER degree.
- IWANT repair and first-contact EAGER senders now go through the same bounded
  score-aware maintenance path instead of directly expanding EAGER membership.
- Added rate-limited opportunistic grafting so a substantially better LAZY peer
  can replace one low-score EAGER peer while the mesh remains within degree
  bounds.
- ADR-009 now documents how PlumTree `MIN_EAGER_DEGREE`, `MAX_EAGER_DEGREE`,
  LAZY peers, and opportunistic grafting map to Gossipsub-style mesh parameters.

## [0.5.29] - 2026-05-03

### Added

- PubSub peer-score diagnostics now include per-topic score components for
  EAGER/LAZY/cooled peers, including decayed send successes, timeouts, cooling
  events, recovery probes, and recovery successes.

### Changed

- PlumTree mesh selection now folds send-side health into peer scores so
  outbound timeouts and cooling events reduce future EAGER eligibility, while
  successful recovery sends rebuild trust gradually.
- Topic peer refresh now uses the same score-aware degree maintenance as the
  background maintainer instead of bulk-promoting connected LAZY peers.

### Fixed

- Score cleanup now retains fresh send-side evidence for the full cooling/backoff
  horizon, preventing long-backoff peers from looking freshly healthy too early.

### Compatibility

- `PubSubStageStatsSnapshot` has a new public `peer_scores` field. Consumers
  that construct this diagnostic snapshot directly with a struct literal may
  need to add the field; serde/JSON consumers remain additive-compatible.

## [0.5.28] - 2026-05-03

### Added

- PubSub outbound sends now enforce a per-peer concurrency budget: one EAGER/data
  send plus a small control-plane budget for IHAVE, IWANT, and anti-entropy.
- `PubSubStageStatsSnapshot::outbound_budget_exhausted` exposes skipped sends
  caused by a peer already consuming its outbound PubSub permits.

### Fixed

- Repeated outbound budget pressure now feeds the existing slow-peer cooling
  path, so one overloaded peer cannot keep spawning fresh send tasks while
  waiting for timeout-based suppression.
- Outbound send permits are released on completion, timeout, panic, and caller
  cancellation, preventing leaked peer budget after aborted sends.

## [0.5.27] - 2026-05-03

### Fixed

- PubSub slow-peer recovery now uses a single post-cooldown probe per
  peer/topic. A failed probe immediately re-suppresses the peer with
  exponential backoff instead of allowing another full timeout window.
- GRAFT and degree maintenance no longer re-admit peers whose cooldown has
  expired until a recovery probe succeeds.
- Recovery-probe diagnostics now distinguish `cooldown`, `recovery_ready`, and
  `recovery_probe` states, and clear stale probe diagnostics when topics are
  reaped or disappear before result recording.

## [0.5.26] - 2026-05-03

### Fixed

- PubSub slow-peer cooling now also applies to single-peer recovery/control sends
  (IWANT, anti-entropy, and EAGER replies to IWANT). These paths previously used
  the bounded send timeout but did not update the per-topic cooling state, so a
  cooled peer could keep consuming 750 ms send slots outside normal EAGER fanout.

## [0.5.25] - 2026-05-03

### Added

- PubSub sender-side slow-peer cooling for PlumTree fanout. Peers that repeatedly
  hit the per-peer send timeout on a topic are temporarily demoted from EAGER to
  LAZY and skipped during the cooldown, freeing dispatcher capacity without a
  daemon restart.
- `PubSubStageStatsSnapshot::suppressed_peers` diagnostics showing cooled
  peer/topic entries, cooldown expiry, recent timeout rate, and affected topic
  count.

### Fixed

- Periodic topic peer refresh no longer immediately re-promotes a peer that is
  actively cooling after send-side timeouts.
- Cooled peers are re-admitted after cooldown expiry through the normal PlumTree
  maintenance/refresh path instead of requiring operator restart.

## [0.5.23] - 2026-04-27

### Fixed

- Presence beacon fanout now sends to peers concurrently with a bounded timeout,
  preventing one slow or wedged peer from delaying delivery to the rest of the
  mesh.
- Increased the per-peer presence beacon send timeout to 15 seconds now that
  fanout is concurrent, reducing false timeouts on high-latency live links
  without reintroducing head-of-line blocking.

## [0.5.22] - 2026-04-26

### Fixed

- Presence beacon sends are bounded by a timeout so a stalled peer cannot wedge
  the beacon task indefinitely.
- Presence beacon fanout snapshots groups and broadcast peers before network I/O,
  so no broadcast peer lock is held across awaited sends.
- Added `PresenceManager::replace_broadcast_peers()` for authoritative fanout
  refresh and stale-peer pruning by callers.

## [0.5.20] - 2026-04-23

### Changed

- Bumped `ant-quic` to `0.27.4`, picking up the dual-stack CPU-spin fix in
  `DualStackSocket::create_io_poller` (AND-combine v4/v6 writability). No
  saorsa-gossip source changes; all 11 workspace crates re-published at
  0.5.20 for a consistent lockstep upgrade across `saorsa-gossip-{types,
  transport, membership, pubsub, presence, crdt-sync, groups, identity,
  coordinator, rendezvous, runtime}`.

## [0.5.14] - 2026-04-09

### Changed

- Updated `ant-quic` to `0.26.1`
- Saorsa Gossip now relies on ant-quic's built-in first-party mDNS discovery and additive UPnP handling for zero-config transport connectivity

### Documentation

- Updated transport documentation to reflect that local discovery and router-assisted reachability live in ant-quic rather than in gossip-specific code
- Refreshed ADR-011 to note the expanded ant-quic transport responsibilities in the current stack

## [0.5.11] - 2026-04-01

### Changed

- Updated `ant-quic` to 0.24.5 (NAT traversal coordination now uses PeerId-based lookups instead of SocketAddr)
- Updated `saorsa-pqc` to 0.5

## [0.5.3] - 2026-03-07

### Fixed

- **Best-effort EAGER forwarding**: A single `send_to_peer` failure no longer aborts the
  entire forwarding loop. Failures are logged as warnings and forwarding continues to
  remaining peers.
- **Serialization error propagation**: Re-serialization failures in `handle_eager` now
  propagate as `Err` rather than being silently swallowed as `Ok(())`.
- **Serialization hoisted outside loop**: `postcard::to_stdvec` is now called once before
  the per-peer forwarding loop instead of once per peer.

### Added

- **`set_topic_peers`** on `PubSub` trait and `PlumtreePubSub`: atomically replaces topic
  peer membership by pruning disconnected peers from eager/lazy sets and adding newly
  connected peers as eager peers. Respects existing PRUNE decisions (lazy peers that are
  still connected remain lazy). Default trait implementation falls back to
  `initialize_topic_peers` (add-only); override for full prune-and-replace semantics.

## [0.4.3] - 2026-02-01

### Changed

- Updated ant-quic dependency to 0.21.0 (from 0.20.1)
  - Adapted to API change: `recv()` no longer takes a Duration parameter

## [0.4.2] - 2026-01-31

### Changed

- **Coordinator roles are now hints, not filters** ("measure, don't trust")
  - Bootstrap selection uses all peers; roles only influence sort order
  - `find_coordinator()` now uses gossip cache adverts directly
  - `handle_find_query()` returns all adverts sorted by hint weight
  - Removed capability-based filtering from ant-quic integration

### Documentation

- Added core principle #7: "Measure, Don't Trust" to DESIGN.md
- Updated coordinator crate description in README.md
- Updated ADR-004 (Seedless Bootstrap) with hints clarification
- Updated ADR-009 (Peer Scoring) with hint-based bootstrap example
- Updated module docs in `lib.rs` to clarify roles are hints

### Removed

- `select_best_coordinator()` and `get_addr_for_method()` methods (replaced by hint-sorted advert selection)
- Capability setting in `insert_advert()` (capabilities are now measured, not trusted)

## [0.4.1] - 2026-01-30

### Changed

- Updated ant-quic dependency to 0.20.1 (from 0.20.0)
  - Includes latest bug fixes and improvements from ant-quic

## [0.4.0] - 2026-01-24

### Changed

- **Transport Layer Simplification** (Milestone 3)
  - Upgraded ant-quic from 0.19 to 0.20 with native multi-transport capabilities
  - Removed custom `TransportMultiplexer` in favor of ant-quic's `TransportRegistry`
  - Removed custom `MultiplexedGossipTransport` in favor of direct `UdpTransportAdapter`
  - Removed `BleTransportAdapter` stub - use ant-quic's native BLE transport
  - Simplified `GossipTransport` trait: removed `send_with_request()` method
  - Runtime now uses `UdpTransportAdapter` directly

### Removed

- `TransportMultiplexer`, `TransportRegistry`, `TransportRequest` (use ant-quic native)
- `MultiplexedGossipTransport` wrapper
- `BleTransportAdapter` stub
- `transport_benchmark.rs` example
- ~4,130 lines of redundant code

### Documentation

- Updated README.md transport section
- Updated benchmarks.md to reflect simplified architecture
- Added ADR-011: Transport Layer Simplification

## [0.3.0] - 2026-01-23

### Added

- **Transport Multiplexing Architecture**
  - `TransportAdapter` trait for pluggable transport backends
  - `TransportMultiplexer` for capability-based routing
  - `MultiplexedGossipTransport` implementing `GossipTransport` trait
  - `TransportCapability` enum: `LowLatencyControl`, `BulkTransfer`, `Broadcast`, `OfflineReady`
  - `TransportDescriptor` enum: `Udp`, `Ble`, `Lora`, `Custom`

- **Transport Request Builder**
  - `TransportRequest` with fluent API: `require()`, `exclude()`, `prefer()`
  - Convenience constructors: `low_latency_control()`, `bulk_transfer()`, `offline_ready()`
  - `send_with_request()` method on `GossipTransport`

- **Configuration & Context**
  - `GossipContext` struct for simplified runtime configuration
  - `GossipContextBuilder` with builder pattern
  - Integration with `GossipRuntimeBuilder`

- **Transport Hints in Peer Discovery**
  - `TransportHint` struct for multi-transport peer discovery
  - Extended `CoordinatorAdvert` with `transport_hints` field
  - Helper methods: `has_transport()`, `available_transports()`, `add_transport_hint()`

- **BLE Transport Stub**
  - `BleTransportAdapter` simulating constrained BLE characteristics
  - 512-byte MTU, 50-150ms latency simulation
  - `MtuExceeded` error variant for MTU enforcement

- **Transport Error Handling**
  - `TransportError` enum with thiserror integration
  - Variants: `ConnectionFailed`, `SendFailed`, `ReceiveFailed`, `PeerNotFound`, `Timeout`, `MtuExceeded`, `NotConnected`, `Internal`

- **Benchmarking**
  - `--multiplexed` flag for `transport_benchmark.rs`
  - `--ble` flag for BLE transport simulation
  - Per-transport statistics display
  - `docs/benchmarks.md` guide

- **Property-Based Tests**
  - 9 proptest tests for capability routing invariants
  - Idempotency, preference overwriting, capability consistency tests

### Changed

- Renamed `AntQuicTransport` to `UdpTransportAdapter`
- Moved transport file from `ant_quic_transport.rs` to `udp_transport_adapter.rs`
- Membership module now requests `LowLatencyControl` capability
- PubSub module now requests `BulkTransfer` for large messages

### Fixed

- N/A (feature release)

## [0.2.2] - 2026-01-15

### Added

- Complete Milestone 1: Production Bug Fixes & Improvements
- `GossipCacheAdapter` wrapping `Arc<BootstrapCache>` with gossip-specific advert storage
- Complete FOAF discovery with query forwarding and response aggregation
- Complete HyParView shuffle protocol implementation

### Fixed

- PeerId-to-public-key binding verification in `handle_advert()`
- FOAF response structural validation
- `select_best_from_adverts()` logic bug
- Silent serialization failures now logged
- Lock contention warnings added

## [0.2.1] - 2026-01-10

### Added

- Initial public release
- HyParView membership protocol
- Plumtree PubSub protocol
- SWIM failure detection
- Delta-CRDT synchronization (OR-Set, LWW-Register, Rga)
- Presence beacons and coordinator discovery
