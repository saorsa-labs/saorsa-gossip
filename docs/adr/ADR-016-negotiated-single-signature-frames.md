# ADR-016: Negotiated Single-Signature Eager Frames with an Inner-Signature Validator Registry

- **Status:** Proposed
- **Date:** 2026-12-10
- **Decision owners:** David Irvine
- **Reviewers:** Fable (design D3: AGREE, no required changes)
- **Supersedes:** none
- **Superseded by:** none
- **Related:** x0x programme item A6 (settlement 1), design D3 (`designs/D3-gossip-single-sig.md`), D3 ruling (David, 9 Dec 2026 23:01: "Approve, but release only after a testnet run shows mixed versions still work"); [ADR-002](ADR-002-post-quantum-cryptography.md), [ADR-012](ADR-012-payload-covering-gossip-signature.md), [ADR-013](ADR-013-explicit-legacy-gossip-egress.md), [ADR-014](ADR-014-modern-only-release-support.md)

## Context

Every x0x eager message carries two ML-DSA-65 signatures. saorsa-gossip adds an outer origin signature over the `MessageHeader` (made with the machine key, ADR-012), and x0x adds an inner signature with the agent key inside the payload. Together with the outer public key (or key reference), roughly 6.6 KB of each message is cryptographic material. Settlement 1 of programme item A6 keeps only the inner agent signature on links where both ends can rely on it.

The pieces needed already exist:

- Content-bound v3 message ids (`CAP_CONTENT_BOUND_MSG_ID`): `msg_id = BLAKE3(domain ‖ topic ‖ BLAKE3(payload))`, recomputed by the receiver.
- Per-session capability negotiation (`Control::Capabilities`), which is immutable per session generation and requires an exact confirmation echo before egress may use a capability.
- A precedent for unsigned frames on mutually authenticated ML-DSA-65 + ML-KEM-768 QUIC sessions (`CAP_UNSIGNED_CONTROL_V1`).
- One place where outbound frames are re-encoded per peer (`PolicyTransport::wire_bytes_for_peer_cached`) and one transport choke point (`PolicyTransport::send_to_peer`).

## Decision Drivers

- Remove the outer signature and key from eager frames where it is redundant, keeping every message authenticated end to end.
- Unchanged bytes for every peer that has not negotiated the feature; 0.7.10 peers must keep working.
- No classical-crypto fallback (ADR-002) and no change to signed v1/v2/v3 encoding, `SignaturePolicy` or the ADR-013 migration grants.
- A relay must not be able to forge, alter, re-topic or replay a message.
- A rollback that takes effect immediately and leaves no persisted state.

## Considered Options

1. Keep both signatures (status quo).
2. Drop the inner x0x signature and rely on the outer saorsa-gossip signature. Rejected: the agent identity is the application's authenticity anchor, and the outer key is the machine key.
3. Drop the outer signature on negotiated sessions, delegating authentication to a per-topic inner-signature validator registered by the application (chosen).
4. Replace the outer signature with a hop-local MAC. Rejected: it authenticates the hop, not the origin, so relays could still forge.

## Decision

We will add a negotiated single-signature (SGSS) eager frame, off by default.

**Capability.** `CAP_SINGLE_SIG_V1 = 1 << 5`, not part of `LOCAL_WAVE2_CAPS`. `PlumtreePubSub::set_single_signature_enabled(true)` adds it to the advertised capabilities (only while Wave 2 capabilities are enabled). SGSS may cross a session only when the session confirmed `CAP_SINGLE_SIG_V1 | CAP_CONTENT_BOUND_MSG_ID`. Egress requires the confirmed echo (`supports_cap`); ingress requires the peer's advertisement and the local bit (`can_accept_cap`). The flag must be set before connecting: a peer's confirmation echo must equal the advertised bitmask exactly, so toggling while handshakes are in flight leaves those sessions on signed frames until their next generation.

**Validator registry.** `register_inner_signature_validator(topic, Arc<dyn InnerSignatureValidator>)` and `unregister_inner_signature_validator(topic)`. The trait method `verify(topic, payload) -> InnerVerdict { Valid { origin } | Invalid }` must be pure, synchronous and bounded, and must verify the inner signature, its binding to `topic` and the full payload, and origin freshness. Only topics with a registered validator are eligible. The registry is separate from the storm-control `TopicValidator`, which still runs afterwards.

**Wire format** (after the optional 7-byte priority hint):

```
off 0   6 B  marker       b"\xffSGSS\x01"
off 6  32 B  topic        TopicId bytes
off 38  var  payload_len  LEB128 varint, canonical, at most 3 bytes, <= 1 MiB + 6000
        n B  payload      application envelope (x0x X0XV4E)
end          no trailing bytes
```

`0xff` is never a `MessageHeader` version (1..=3), and the marker is disjoint from `SGKC\x03`, `SGPH\x01` and `SGCB\x01`. The frame has no msg_id, kind, hop, ttl, timestamp, signature or key: the kind is implicitly `Eager`, and the receiver derives the content-bound v3 msg_id itself, so signed v3 and SGSS copies of one message dedupe together. The reserved key-cache control topic is never valid in an SGSS frame.

**Ingress order.** (1) Admit: an authenticated session, the negotiated capability pair, a registered validator, and a non-registered (ADR-013) topic; otherwise the frame is refused and the sender is scored invalid. (2) Read-only dedupe on the recomputed id, so a duplicate costs no verification. (3) Inner verification; `Invalid` drops the frame, scores the sender and never marks the id seen. (4) The existing pipeline: seen and cache insert (marked unsigned-only), payload replay, storm validator, delivery, eager forward and pending IHAVE. Per-signer accounting uses the validator's `origin`. `migration.ingress` is skipped because ADR-013 applies only to signed frames.

**Egress.** The origin still signs the outer header once and keeps the signed copy. The per-peer encoder emits SGSS only for a v3 eager frame on an eligible topic, when the kill switch is off and the peer's session confirmed the capability pair; otherwise today's bytes go out unchanged. A copy that arrived unsigned is never re-signed locally and is only sent, advertised by IHAVE or served by IWANT/anti-entropy to peers that negotiated. Each skip is counted in `SingleSigStatsSnapshot::unservable`. `PolicyTransport::send_to_peer` refuses SGSS on a non-negotiated session, and refuses a raw v3 eager frame with no outer signature, as a final choke point.

**Rollback.** `set_single_signature_egress_killed(true)` stops SGSS egress at once while still accepting inbound SGSS. `set_single_signature_enabled(false)` stops negotiation on new sessions. No state is persisted.

## Security

- **Forgery.** The receiver computes the msg_id from the exact `(topic, payload)` the validator checked. A changed payload or topic gives a new id that must pass inner verification by itself, and a colliding id needs byte-identical `(topic, payload)`, that is, a genuine duplicate. Re-topicing and cross-topic replay fail the validator's topic binding.
- **The validator is the security boundary.** A topic is forgeable through SGSS exactly when its validator is wrong. saorsa-gossip refuses SGSS on any topic without one.
- **Freshness moves to the validator.** SGSS carries no timestamp, so the saorsa-gossip v3 signed-freshness gate (`CONTENT_BOUND_FRESHNESS_WINDOW_SECS` / `CONTENT_BOUND_MAX_FUTURE_SKEW_SECS`) does not run for these frames. Freshness rests entirely on the validator contract (x0x: the ±300 s X0XV4E origin-timestamp window). This is the one v3 defence SGSS gives up at the saorsa-gossip layer.
- **DoS.** Inner verification runs without an outer pre-check. Its cost is bounded by session admission, existing rate limits, and dedupe running before verification.
- **Post-quantum only.** The inner signature is ML-DSA-65; no classical fallback is introduced (ADR-002).

## Consequences

### Positive

- On negotiated links an eager message carries 3,309 + 32 = 3,341 crypto bytes (inner signature and key reference) instead of an extra outer 3,309-byte signature plus a 1,952-byte key or 32-byte reference. The SGSS framing overhead is 6 + 32 + varint (1–3) bytes.
- Non-negotiating peers, including 0.7.10, see unchanged bytes.

### Negative / Trade-offs

- **Mixed-mesh gap.** A node whose only neighbours hold unsigned-only copies cannot get that message from them; it can only get it from the origin or from a node holding a signed copy. Mitigated by the origin keeping a signed copy, measured by the testnet gate below, and closed by a later version floor.
- If a node first receives the SGSS copy, a later signed duplicate is deduped and does not upgrade the cached entry, so that node cannot serve the message to non-negotiated peers.
- In the signed IHAVE flush, a batch that mixes signed v3 ids with unsigned-only ids is offered in full only to peers that can receive SGSS; content-bound-only peers on that path get the non-v3 part of the batch.

### Neutral / Operational

- Process-local counters: `PlumtreePubSub::single_signature_stats()`.
- The x0x wiring (X0XV4E emission, validator registration, config flag) is a separate change.

## Validation

- Deterministic in-process tests (`crates/pubsub/src/single_sig_tests.rs`): payload flip, topic swap, cross-topic replay and origin forgery are never delivered, cached, forwarded or marked seen; a topic without a validator refuses SGSS; non-negotiated and sessionless senders are refused; golden-identical bytes for non-negotiated peers; unconfirmed capabilities stay signed; an unsigned-only relay copy never reaches old eager, lazy or IWANT peers; legacy and default-off interop both ways (with capability bits 0–4 still confirmed against a peer that echoes the unknown bit); dedupe in both orders; the kill switch; and the crypto-byte budget (≤ 3,600) with an X0XV4E-sized fixture. Decoder proptests cover round-trip, arbitrary input, truncation, trailing bytes and oversize; `fuzz/` holds an out-of-gate `cargo fuzz` target.
- **Release gate (D3 ruling):** no tagged release or crates.io publish containing this change until a testnet run with mixed versions (0.7.10 nodes plus this build with the flag on) shows every node receiving every message. The evidence goes in the release PR.

## Notes for AI-assisted work

AI tools may help draft this ADR, but **must not mark it Accepted without human review**. Accepted ADRs are immutable: create a new superseding ADR rather than editing an Accepted ADR.
