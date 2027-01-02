//! Negotiated, hop-local compression of the outer ML-DSA public key.
//!
//! The signed `MessageHeader` is never rewritten here. A distinct marker is
//! carried only on sessions which exchanged signed legacy Ping controls.

use crate::GossipMessage;
use anyhow::{anyhow, ensure, Result};
use bytes::Bytes;
use lru::LruCache;
use saorsa_gossip_transport::AuthenticatedSession;
use saorsa_gossip_types::{PeerId, TopicId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const WIRE_MARKER: &[u8; 6] = b"\xffSGKC\x03";
/// Issue #99: 6-byte magic marker for the 7-byte hop-local priority hint prefix
/// (`PRIORITY_HINT_MARKER` + 1-byte [`saorsa_gossip_types::TopicPriority`] tag)
/// placed ahead of a signed/v3 PubSub frame or Wave 2 unsigned control batch.
/// Negotiated per session via [`CAP_PRIORITY_HINT_V1`]. `0xff` cannot collide
/// with legacy `MessageHeader` versions (`1..=3`), and `SGPH\x01` is disjoint
/// from `WIRE_MARKER` (`SGKC\x03`) and `CONTROL_BATCH_MARKER` (`SGCB\x01`).
pub(crate) const PRIORITY_HINT_MARKER: &[u8; 6] = b"\xffSGPH\x01";
pub(crate) const PRIORITY_HINT_PREFIX_LEN: usize = PRIORITY_HINT_MARKER.len() + 1;
pub(crate) const CONTROL_DOMAIN: &str = "saorsa-gossip/key-cache-control/v1";
pub(crate) const MAX_KEY_CACHE_CONTROL_BYTES: usize = 65_536;
const CONTROL_MAGIC: [u8; 8] = *b"SGKEYC01";
pub(crate) const KEY_BYTES: usize = 1_952;
pub(crate) const SIGNATURE_BYTES: usize = 3_309;
const MAX_CONTROL_ITEMS: usize = 32;
const MAX_SESSIONS: usize = 1_024;
const MAX_QUEUED_IDS_PER_SESSION: usize = 64;
const MAX_PENDING_PER_SESSION: usize = 16;
const MAX_PENDING_BYTES_PER_SESSION: usize = 256 * 1024;
const MAX_PENDING_GLOBAL: usize = 1_024;
const MAX_PENDING_BYTES_GLOBAL: usize = 8 * 1024 * 1024;
const PENDING_TTL: Duration = Duration::from_secs(5);
/// Wave 1 (#136): allow new sessions to exchange Hello + initial Ack/Request
/// controls in one RTT instead of stalling behind a 1/s (burst 2) bucket,
/// while still bounding control traffic against DoS.
const CONTROL_BURST: f64 = 8.0;
const CONTROL_REFILL_PER_SEC: f64 = 4.0;
/// Bounded retry budget for `Control::Hello` and `Control::Capabilities`
/// handshakes on a session generation when an initial control frame or its
/// confirmation echo is dropped in flight (e.g. connect/generation race or
/// UDP loss). Backoff doubles per attempt (1 s, 2 s, 4 s, 8 s) and stops
/// cleanly so genuine pre-SG76 or legacy `<= 0.5.97` peers are never spammed.
/// Such a peer sees at most this many extra `Hello`s per generation, and never
/// a second `Capabilities` probe: until a peer has proved it speaks
/// `Capabilities`, only `Hello` (which every SG76 peer understands and treats
/// as idempotent) is retried.
const MAX_HANDSHAKE_RETRIES: u8 = 4;
const HANDSHAKE_RETRY_BASE: Duration = Duration::from_secs(1);
const CAPS_REPROBE_DELAYS: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(600),
    Duration::from_secs(3_600),
];
const HANDSHAKE_HOLD_SESSION_CUTOFF: Duration = Duration::from_secs(16);

fn handshake_retry_delay(retries: u8) -> Duration {
    HANDSHAKE_RETRY_BASE.saturating_mul(1u32 << retries.min(MAX_HANDSHAKE_RETRIES))
}

/// Wave 2 (#137): wire `PRUNE` & `GRAFT` + 80 ms / 40 ms GRAFT timers.
pub(crate) const CAP_WIRE_PRUNE_GRAFT: u64 = 1 << 0;
/// Wave 2 (#137): GossipSub v1.2 `IDONTWANT` for messages >= 1 KiB.
pub(crate) const CAP_IDONTWANT: u64 = 1 << 1;
/// Wave 2 (#137): unsigned coalesced 1-hop control frames over mutual
/// ML-DSA-65 + ML-KEM-768 QUIC sessions.
pub(crate) const CAP_UNSIGNED_CONTROL_V1: u64 = 1 << 2;
/// Wave 2 (#137, P2c): content-bound `msg_id` (`MessageHeader` v3 with signed
/// freshness timestamp).
pub(crate) const CAP_CONTENT_BOUND_MSG_ID: u64 = 1 << 3;
/// Issue #99: hop-local 7-byte priority hint prefix (`PRIORITY_HINT_MARKER` +
/// 1-byte [`saorsa_gossip_types::TopicPriority`] tag) for pre-classification of
/// unregistered topics under receive-pump pressure.
pub(crate) const CAP_PRIORITY_HINT_V1: u64 = 1 << 4;
pub(crate) const CAP_SINGLE_SIG_V1: u64 = 1 << 5;
pub(crate) const SINGLE_SIG_SESSION_CAPS: u64 = CAP_SINGLE_SIG_V1 | CAP_CONTENT_BOUND_MSG_ID;
pub(crate) const CAP_KEY_DOMAIN_V1: u64 = 1 << 6;
/// P1.6: carry post-confirmation `KeyCache` controls (`Ack`, `Request`,
/// `Response`, domain-tagged variants, and subsequent `Capabilities` — never
/// `Hello`) unsigned inside `\xffSGCB\x01`.
pub(crate) const CAP_UNSIGNED_KEY_CONTROL_V1: u64 = 1 << 7;
pub(crate) const UNSIGNED_KEY_CONTROL_CAPS: u64 =
    CAP_UNSIGNED_CONTROL_V1 | CAP_UNSIGNED_KEY_CONTROL_V1;
/// Full Wave 2 capability bitmask advertised by this build.
pub(crate) const LOCAL_WAVE2_CAPS: u64 = CAP_WIRE_PRUNE_GRAFT
    | CAP_IDONTWANT
    | CAP_UNSIGNED_CONTROL_V1
    | CAP_CONTENT_BOUND_MSG_ID
    | CAP_PRIORITY_HINT_V1
    | CAP_KEY_DOMAIN_V1
    | CAP_UNSIGNED_KEY_CONTROL_V1;

/// Hash domain binding a 32-byte key identifier to an ML-DSA-65 public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum KeyDomain {
    /// Transport machine key ID (`SHA-256("AUTONOMI_PEER_ID_V2:" || pk)`).
    TransportPeerV2,
    /// Application agent key ID (`SHA-256(pk)`).
    AgentSha256,
}

/// Domain-separated 32-byte reference to a `1,952`-byte ML-DSA-65 public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KeyRef {
    /// Hash domain used to derive `id` from the public key bytes.
    pub domain: KeyDomain,
    /// 32-byte digest of the public key under `domain`.
    pub id: [u8; 32],
}

impl KeyRef {
    /// Construct a domain-tagged 32-byte key reference.
    pub const fn new(domain: KeyDomain, id: [u8; 32]) -> Self {
        Self { domain, id }
    }

    /// Wrap a transport [`PeerId`] in [`KeyDomain::TransportPeerV2`].
    pub const fn transport_peer_v2(peer_id: PeerId) -> Self {
        Self {
            domain: KeyDomain::TransportPeerV2,
            id: peer_id.to_bytes(),
        }
    }

    /// Wrap a 32-byte `SHA-256(pk)` agent ID in [`KeyDomain::AgentSha256`].
    pub const fn agent_sha256(id: [u8; 32]) -> Self {
        Self {
            domain: KeyDomain::AgentSha256,
            id,
        }
    }

    /// Derive the canonical [`KeyRef`] for `public_key` under `domain`.
    pub fn from_public_key(domain: KeyDomain, public_key: &[u8]) -> Self {
        match domain {
            KeyDomain::TransportPeerV2 => Self::transport_peer_v2(PeerId::from_pubkey(public_key)),
            KeyDomain::AgentSha256 => {
                let digest = Sha256::digest(public_key);
                let mut id = [0u8; 32];
                id.copy_from_slice(&digest);
                Self { domain, id }
            }
        }
    }

    /// Verify that `public_key` is a `1,952`-byte ML-DSA-65 public key whose
    /// digest under `self.domain` equals `self.id`.
    pub fn matches(&self, public_key: &[u8]) -> bool {
        public_key.len() == KEY_BYTES
            && Self::from_public_key(self.domain, public_key).id == self.id
    }
}

/// Cloneable handle to a [`PlumtreePubSub`](crate::PlumtreePubSub) instance's
/// domain-separated key cache for synchronous [`InnerSignatureValidator`](crate::InnerSignatureValidator)
/// lookups and verified key pre-warming.
#[derive(Clone)]
pub struct KeyCacheHandle {
    inner: Arc<Mutex<KeyCache>>,
}

impl KeyCacheHandle {
    pub(crate) fn new(inner: Arc<Mutex<KeyCache>>) -> Self {
        Self { inner }
    }

    /// Resolve `key_ref` from the verified key cache, updating hit/miss counters.
    pub fn lookup(&self, key_ref: KeyRef) -> Option<Arc<[u8]>> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut cache| cache.lookup_arc_counted(key_ref))
    }

    /// Inspect `key_ref` in the verified key cache without mutating counters or LRU order.
    pub fn peek(&self, key_ref: KeyRef) -> Option<Arc<[u8]>> {
        self.inner
            .lock()
            .ok()
            .and_then(|cache| cache.lookup_arc_ref(key_ref))
    }

    /// Admit a verified `1,952`-byte ML-DSA-65 public key under `key_ref` if its
    /// domain hash matches. Returns `false` and increments `hash_mismatches` otherwise.
    pub fn insert_verified(&self, key_ref: KeyRef, public_key: Vec<u8>) -> bool {
        self.inner
            .lock()
            .is_ok_and(|mut cache| cache.note_verified_key_ref(key_ref, public_key, None))
    }
}

pub(crate) fn has_priority_hint(bytes: &[u8]) -> bool {
    bytes.starts_with(PRIORITY_HINT_MARKER)
}

pub(crate) fn prepend_priority_hint(
    priority: saorsa_gossip_types::TopicPriority,
    inner: &Bytes,
) -> Bytes {
    let tag: u8 = match priority {
        saorsa_gossip_types::TopicPriority::Bulk => 0,
        saorsa_gossip_types::TopicPriority::Normal => 1,
        saorsa_gossip_types::TopicPriority::Critical => 2,
    };
    let mut out = Vec::with_capacity(PRIORITY_HINT_PREFIX_LEN + inner.len());
    out.extend_from_slice(PRIORITY_HINT_MARKER);
    out.push(tag);
    out.extend_from_slice(inner);
    out.into()
}

pub(crate) fn strip_priority_hint(
    frame: &[u8],
) -> Result<(Option<saorsa_gossip_types::TopicPriority>, &[u8])> {
    let Some(rest) = frame.strip_prefix(PRIORITY_HINT_MARKER) else {
        return Ok((None, frame));
    };
    let (&tag, inner) = rest
        .split_first()
        .ok_or_else(|| anyhow!("truncated priority hint prefix"))?;
    let priority = match tag {
        0 => saorsa_gossip_types::TopicPriority::Bulk,
        2 => saorsa_gossip_types::TopicPriority::Critical,
        _ => return Err(anyhow!("invalid priority hint tag {tag}")),
    };
    ensure!(
        !inner.starts_with(PRIORITY_HINT_MARKER),
        "nested priority hint prefix is not allowed"
    );
    Ok((Some(priority), inner))
}

pub(crate) fn control_topic() -> TopicId {
    TopicId::from_entity(CONTROL_DOMAIN)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum KeyMaterial {
    Full { key_id: PeerId, public_key: Vec<u8> },
    Ref { key_id: PeerId },
}

#[derive(Debug, Serialize, Deserialize)]
struct WireMessage {
    header: saorsa_gossip_types::MessageHeader,
    payload: Option<Bytes>,
    signature: Vec<u8>,
    key: KeyMaterial,
}

pub(crate) fn encode(message: &GossipMessage, reference: bool) -> Result<Bytes> {
    ensure!(
        message.public_key.len() == KEY_BYTES,
        "invalid ML-DSA public key size"
    );
    ensure!(
        message.signature.len() == SIGNATURE_BYTES,
        "invalid ML-DSA signature size"
    );
    let key_id = PeerId::from_pubkey(&message.public_key);
    let key = if reference {
        KeyMaterial::Ref { key_id }
    } else {
        KeyMaterial::Full {
            key_id,
            public_key: message.public_key.clone(),
        }
    };
    let wire = WireMessage {
        header: message.header.clone(),
        payload: message.payload.clone(),
        signature: message.signature.clone(),
        key,
    };
    let mut bytes = Vec::with_capacity(
        WIRE_MARKER.len()
            + 128
            + message.payload.as_ref().map_or(0, Bytes::len)
            + SIGNATURE_BYTES
            + KEY_BYTES,
    );
    bytes.extend_from_slice(WIRE_MARKER);
    bytes.extend_from_slice(&postcard::to_stdvec(&wire)?);
    Ok(bytes.into())
}

pub(crate) fn is_v3(bytes: &[u8]) -> bool {
    bytes.starts_with(WIRE_MARKER)
}

/// Parse postcard lengths without materializing payload, signature, or key.
/// In particular, a forged `Vec` length cannot allocate before the ML-DSA
/// shape and exact trailing-byte checks have passed.
fn take_varint(input: &mut &[u8]) -> Result<usize> {
    let mut value = 0u128;
    for index in 0..10 {
        let (&byte, rest) = input
            .split_first()
            .ok_or_else(|| anyhow!("truncated postcard length"))?;
        *input = rest;
        value |= u128::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Ok(usize::try_from(value)?);
        }
    }
    Err(anyhow!("oversized postcard length"))
}

fn skip(input: &mut &[u8], len: usize) -> Result<()> {
    *input = input
        .get(len..)
        .ok_or_else(|| anyhow!("truncated postcard field"))?;
    Ok(())
}

fn take_payload(input: &mut &[u8], cap: Option<usize>) -> Result<()> {
    let (&tag, rest) = input
        .split_first()
        .ok_or_else(|| anyhow!("missing payload tag"))?;
    *input = rest;
    match tag {
        0 => Ok(()),
        1 => {
            let len = take_varint(input)?;
            if let Some(cap) = cap {
                ensure!(len <= cap, "key-cache control payload exceeds cap");
            }
            skip(input, len)
        }
        _ => Err(anyhow!("malformed payload tag")),
    }
}

fn take_sized_vec(input: &mut &[u8], expected: usize, label: &'static str) -> Result<()> {
    let len = take_varint(input)?;
    ensure!(len == expected, "invalid {label} size");
    skip(input, len)
}

pub(crate) fn preflight_legacy_control(bytes: &[u8]) -> Result<bool> {
    let (header, mut rest) =
        postcard::take_from_bytes::<saorsa_gossip_types::MessageHeader>(bytes)?;
    if header.topic != control_topic() {
        return Ok(false);
    }
    ensure!(
        header.kind == saorsa_gossip_types::MessageKind::Ping,
        "invalid key-cache control kind"
    );
    take_payload(&mut rest, Some(MAX_KEY_CACHE_CONTROL_BYTES))?;
    take_sized_vec(&mut rest, SIGNATURE_BYTES, "control signature")?;
    take_sized_vec(&mut rest, KEY_BYTES, "control public key")?;
    ensure!(rest.is_empty(), "trailing key-cache control frame bytes");
    Ok(true)
}

fn preflight_v3(body: &[u8]) -> Result<saorsa_gossip_types::MessageHeader> {
    let (header, mut rest) = postcard::take_from_bytes::<saorsa_gossip_types::MessageHeader>(body)?;
    let reserved_control = header.topic == control_topic();
    if reserved_control {
        ensure!(
            header.kind == saorsa_gossip_types::MessageKind::Ping,
            "invalid key-cache control kind"
        );
    }
    let control_cap = reserved_control.then_some(MAX_KEY_CACHE_CONTROL_BYTES);
    take_payload(&mut rest, control_cap)?;
    take_sized_vec(&mut rest, SIGNATURE_BYTES, "v3 signature")?;
    let variant = take_varint(&mut rest)?;
    ensure!(variant <= 1, "invalid key material tag");
    skip(&mut rest, 32)?;
    if variant == 0 {
        take_sized_vec(&mut rest, KEY_BYTES, "v3 public key")?;
    }
    ensure!(rest.is_empty(), "trailing key-cache frame bytes");
    Ok(header)
}

/// Structural, allocation-free inspection for pre-dispatch routing gates.
/// Authentication and topic policy still belong to the normal dispatcher.
pub(crate) fn inspect_header(bytes: &[u8]) -> Result<(saorsa_gossip_types::MessageHeader, bool)> {
    if let Some(body) = bytes.strip_prefix(WIRE_MARKER) {
        let header = preflight_v3(body)?;
        let reserved_control = header.topic == control_topic();
        return Ok((header, reserved_control));
    }

    let (header, mut rest) =
        postcard::take_from_bytes::<saorsa_gossip_types::MessageHeader>(bytes)?;
    let reserved_control = header.topic == control_topic();
    if reserved_control {
        preflight_legacy_control(bytes)?;
    } else {
        take_payload(&mut rest, None)?;
        take_sized_vec(&mut rest, SIGNATURE_BYTES, "legacy signature")?;
        take_sized_vec(&mut rest, KEY_BYTES, "legacy public key")?;
        // The existing dispatcher tolerates trailing bytes for ordinary,
        // unregistered legacy topics. Keep their topic gates active too.
    }
    Ok((header, reserved_control))
}

#[derive(Debug)]
pub(crate) enum Decoded {
    Full(GossipMessage, PeerId),
    Ref(GossipMessage, PeerId),
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Decoded> {
    let body = bytes
        .strip_prefix(WIRE_MARKER)
        .ok_or_else(|| anyhow!("missing key-cache wire marker"))?;
    let _ = preflight_v3(body)?;
    let (
        WireMessage {
            header,
            payload,
            signature,
            key,
        },
        trailing,
    ) = postcard::take_from_bytes(body)?;
    ensure!(trailing.is_empty(), "trailing key-cache frame bytes");
    ensure!(
        signature.len() == SIGNATURE_BYTES,
        "invalid ML-DSA signature size"
    );
    match key {
        KeyMaterial::Full { key_id, public_key } => {
            ensure!(
                public_key.len() == KEY_BYTES,
                "invalid ML-DSA public key size"
            );
            ensure!(
                PeerId::from_pubkey(&public_key) == key_id,
                "key ID hash mismatch"
            );
            Ok(Decoded::Full(
                GossipMessage {
                    header,
                    payload,
                    signature,
                    public_key,
                },
                key_id,
            ))
        }
        KeyMaterial::Ref { key_id } => Ok(Decoded::Ref(
            GossipMessage {
                header,
                payload,
                signature,
                public_key: Vec::new(),
            },
            key_id,
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ControlPayload {
    magic: [u8; 8],
    version: u8,
    pub(crate) body: Control,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Control {
    Hello {
        key_ref_version: u8,
    },
    Ack {
        key_ids: Vec<PeerId>,
    },
    Request {
        key_ids: Vec<PeerId>,
    },
    Response {
        entries: Vec<(PeerId, Vec<u8>)>,
    },
    /// Wave 2 (#137): additive session capability bitmask exchanged per
    /// authenticated session generation AFTER `Hello { key_ref_version: 1 }`.
    /// Legacy `<= 0.5.97` peers still negotiate SG76 via `Hello` and never
    /// reply with `Capabilities`, so mutual Wave 2 capability remains false.
    ///
    /// Outbound Wave 2 activation requires two-phase confirmation: once a peer
    /// receives our `flags`, it echoes them back in `acked_peer_flags`. This
    /// prevents one-way capability desync if an initial `Capabilities` frame
    /// is lost or dropped in flight.
    Capabilities {
        flags: u64,
        acked_peer_flags: Option<u64>,
    },
    DomainAck {
        keys: Vec<KeyRef>,
    },
    DomainRequest {
        keys: Vec<KeyRef>,
    },
    DomainResponse {
        entries: Vec<(KeyRef, Vec<u8>)>,
    },
}

pub(crate) fn encode_control(body: Control) -> Result<Bytes> {
    validate_control(&body)?;
    let payload = postcard::to_stdvec(&ControlPayload {
        magic: CONTROL_MAGIC,
        version: 1,
        body,
    })?;
    ensure!(
        payload.len() <= MAX_KEY_CACHE_CONTROL_BYTES,
        "key-cache control payload exceeds cap"
    );
    Ok(payload.into())
}

pub(crate) fn decode_control(payload: &[u8]) -> Result<Control> {
    ensure!(
        payload.len() <= MAX_KEY_CACHE_CONTROL_BYTES,
        "key-cache control payload exceeds cap"
    );
    let (value, trailing): (ControlPayload, _) = postcard::take_from_bytes(payload)?;
    ensure!(trailing.is_empty(), "trailing key-cache control bytes");
    ensure!(
        value.magic == CONTROL_MAGIC && value.version == 1,
        "invalid key-cache control magic or version"
    );
    validate_control(&value.body)?;
    Ok(value.body)
}

/// Allocation-free preflight for `HopControlOp::KeyControl` payloads carried
/// inside `\xffSGCB\x01`, rejecting `Control::Hello` (discriminant `0`) so
/// initial and session-reset `Hello` frames always remain ML-DSA-65 signed.
pub(crate) fn preflight_unsigned_key_control(payload: &[u8]) -> Result<()> {
    ensure!(
        (10..=MAX_KEY_CACHE_CONTROL_BYTES).contains(&payload.len()),
        "invalid unsigned key-cache control payload size"
    );
    ensure!(
        payload[..8] == CONTROL_MAGIC && payload[8] == 1,
        "invalid key-cache control magic or version"
    );
    ensure!(
        payload[9] != 0,
        "key-cache Hello must remain ML-DSA-65 signed"
    );
    ensure!(
        matches!(payload[9], 1..=7),
        "unknown unsigned key-cache control variant"
    );
    Ok(())
}

fn validate_control(control: &Control) -> Result<()> {
    match control {
        Control::Hello { key_ref_version } => {
            ensure!(*key_ref_version == 1, "unsupported key reference version")
        }
        Control::Ack { key_ids } | Control::Request { key_ids } => {
            ensure!(
                !key_ids.is_empty() && key_ids.len() <= MAX_CONTROL_ITEMS,
                "invalid key ID count"
            );
        }
        Control::Response { entries } => {
            ensure!(
                !entries.is_empty() && entries.len() <= MAX_CONTROL_ITEMS,
                "invalid response entry count"
            );
            for (key_id, key) in entries {
                ensure!(key.len() == KEY_BYTES, "invalid response key size");
                ensure!(
                    PeerId::from_pubkey(key) == *key_id,
                    "response key ID hash mismatch"
                );
            }
        }
        Control::Capabilities { .. } => {}
        Control::DomainAck { keys } | Control::DomainRequest { keys } => {
            ensure!(
                !keys.is_empty() && keys.len() <= MAX_CONTROL_ITEMS,
                "invalid key ID count"
            );
        }
        Control::DomainResponse { entries } => {
            ensure!(
                !entries.is_empty() && entries.len() <= MAX_CONTROL_ITEMS,
                "invalid response entry count"
            );
            for (key_ref, key) in entries {
                ensure!(key.len() == KEY_BYTES, "invalid response key size");
                ensure!(key_ref.matches(key), "response key ID hash mismatch");
            }
        }
    }
    Ok(())
}

/// Process-local counters for outer-key wire compression and recovery.
#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct KeyCacheSnapshot {
    /// Ordinary legacy or v3 full-key frames submitted for outbound transport;
    /// a counted submission can still fail during the transport send.
    pub full_out_frames: u64,
    /// Final serialized bytes in outbound full-key frame submissions.
    pub full_out_bytes: u64,
    /// Reference frames submitted for outbound transport.
    pub ref_out_frames: u64,
    /// Serialized bytes in outbound reference frames.
    pub ref_out_bytes: u64,
    /// Decoded inbound full-key frames (verification follows per-kind dispatch).
    pub full_in_frames: u64,
    /// Serialized bytes in inbound full-key frames.
    pub full_in_bytes: u64,
    /// Decoded inbound reference frames and queued reference misses.
    pub ref_in_frames: u64,
    /// Serialized bytes in inbound reference frames.
    pub ref_in_bytes: u64,
    /// Resolved-key cache hits.
    pub cache_hits: u64,
    /// Resolved-key cache misses.
    pub cache_misses: u64,
    /// Resolved-key LRU evictions.
    pub cache_evictions: u64,
    /// Key request control batches emitted.
    pub requests: u64,
    /// Key response control batches emitted.
    pub responses: u64,
    /// Highest count of pending unresolved frames.
    pub pending_frames_high_water: usize,
    /// Highest byte count of pending unresolved frames.
    pub pending_bytes_high_water: usize,
    /// Pending frames discarded after five seconds.
    pub pending_timeouts: u64,
    /// Frames dropped at the adjacent-session cap.
    pub pending_peer_limit_drops: u64,
    /// Frames dropped at the global pending cap.
    pub pending_global_limit_drops: u64,
    /// Invalid cache-control payloads.
    pub malformed_controls: u64,
    /// Full or response keys whose claimed ID did not match their hash.
    pub hash_mismatches: u64,
    /// Pending frames successfully replayed after key fill.
    pub replay_success: u64,
    /// Pending frames failing replay after key fill.
    pub replay_failure: u64,
    /// Response keys dropped because no outstanding request matched that
    /// peer/session — unsolicited keys must never reach the resolved LRU.
    pub unsolicited_response_keys: u64,
    /// Inbound reference frames for topics the local registry marks Critical
    /// while the sender's priority table disagreed; resolved through the
    /// ordinary cache path instead of being dropped.
    pub critical_ref_mismatches: u64,
}

#[derive(Clone)]
struct PendingFrame {
    bytes: Bytes,
    received_at: Instant,
}

#[derive(Default)]
struct PendingKey {
    frames: VecDeque<PendingFrame>,
    requested: bool,
}

struct SessionState {
    generation: u64,
    hello_sent: bool,
    hello_pending: bool,
    hello_received: bool,
    /// An actual `Hello` frame arrived (`hello_received` can also be implied
    /// by `Capabilities`).
    hello_frame_received: bool,
    hello_first_sent_at: Option<Instant>,
    hello_last_sent_at: Option<Instant>,
    hello_retries: u8,
    handshake_hold_until: Option<Instant>,
    handshake_hold_done: bool,
    caps_sent: bool,
    caps_pending: bool,
    caps_received: bool,
    caps_ack_queued: bool,
    caps_ack_sent: bool,
    caps_ack_pending: bool,
    caps_last_sent_at: Option<Instant>,
    caps_retries: u8,
    caps_reprobes: u8,
    caps_reack_count: u8,
    peer_acked_our_caps: bool,
    /// A confirmed peer sent another `Hello`, so it has probably lost its
    /// session state and may have rejected our unsigned adverts. Replay them
    /// once it confirms again.
    replay_adverts: bool,
    peer_caps: u64,
    queued_acks: HashSet<KeyRef>,
    queued_requests: HashSet<KeyRef>,
    queued_responses: HashSet<KeyRef>,
    pending_timeouts: u64,
    tokens: f64,
    last_refill: Instant,
}

impl SessionState {
    fn new(generation: u64, now: Instant) -> Self {
        Self {
            generation,
            hello_sent: false,
            hello_pending: false,
            hello_received: false,
            hello_frame_received: false,
            hello_first_sent_at: None,
            hello_last_sent_at: None,
            hello_retries: 0,
            handshake_hold_until: None,
            handshake_hold_done: false,
            caps_sent: false,
            caps_pending: false,
            caps_received: false,
            caps_ack_queued: false,
            caps_ack_sent: false,
            caps_ack_pending: false,
            caps_last_sent_at: None,
            caps_retries: 0,
            caps_reprobes: 0,
            caps_reack_count: 0,
            peer_acked_our_caps: false,
            replay_adverts: false,
            peer_caps: 0,
            queued_acks: HashSet::new(),
            queued_requests: HashSet::new(),
            queued_responses: HashSet::new(),
            pending_timeouts: 0,
            tokens: CONTROL_BURST,
            last_refill: now,
        }
    }

    fn consume_token(&mut self, now: Instant) -> bool {
        self.tokens = (self.tokens
            + now
                .saturating_duration_since(self.last_refill)
                .as_secs_f64()
                * CONTROL_REFILL_PER_SEC)
            .min(CONTROL_BURST);
        self.last_refill = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }

    /// The peer confirmed Wave 2 on this session, then lost its state. Until
    /// it confirms again it cannot accept Wave 2 frames.
    fn peer_resyncing(&self) -> bool {
        self.replay_adverts && !self.peer_acked_our_caps
    }

    /// Queue one more confirmation echo, within the retry budget.
    fn queue_caps_reack(&mut self) {
        if !self.caps_ack_queued
            && !self.caps_ack_pending
            && self.caps_reack_count < MAX_HANDSHAKE_RETRIES
        {
            self.caps_ack_queued = true;
            self.caps_reack_count = self.caps_reack_count.saturating_add(1);
        }
    }

    fn is_wave2_confirmed(&self, local_caps: u64) -> bool {
        local_caps != 0
            && self.hello_sent
            && self.hello_received
            && self.caps_received
            && self.peer_acked_our_caps
            && (local_caps & self.peer_caps) != 0
    }
}

pub(crate) struct KeyCache {
    resolved: LruCache<KeyRef, Arc<[u8]>>,
    acknowledged: LruCache<(PeerId, u64, KeyRef), ()>,
    announced_inbound: LruCache<(PeerId, u64, KeyRef), ()>,
    sessions: HashMap<PeerId, SessionState>,
    pending: HashMap<(PeerId, u64, KeyRef), PendingKey>,
    pending_frames: usize,
    pending_bytes: usize,
    local_caps: u64,
    /// Lock-free count of active sessions with confirmed mutual Wave 2
    /// capabilities, kept in sync on every session/capability state transition.
    confirmed_wave2_sessions: Arc<AtomicUsize>,
    stats: KeyCacheSnapshot,
}

/// Build a positive LRU capacity. A zero constant (which none of the call
/// sites below can be) degrades to a capacity of one instead of panicking,
/// keeping construction total and `unsafe`-free.
const fn lru_capacity(capacity: usize) -> NonZeroUsize {
    match NonZeroUsize::new(capacity) {
        Some(capacity) => capacity,
        None => NonZeroUsize::MIN,
    }
}

impl Default for KeyCache {
    fn default() -> Self {
        Self {
            resolved: LruCache::new(lru_capacity(2048)),
            acknowledged: LruCache::new(lru_capacity(4096)),
            announced_inbound: LruCache::new(lru_capacity(4096)),
            sessions: HashMap::new(),
            pending: HashMap::new(),
            pending_frames: 0,
            pending_bytes: 0,
            local_caps: LOCAL_WAVE2_CAPS,
            confirmed_wave2_sessions: Arc::new(AtomicUsize::new(0)),
            stats: KeyCacheSnapshot::default(),
        }
    }
}

impl KeyCache {
    pub(crate) fn snapshot(&self) -> KeyCacheSnapshot {
        self.stats.clone()
    }

    pub(crate) fn observe_session(&mut self, session: AuthenticatedSession, now: Instant) -> bool {
        match self.sessions.get(&session.peer) {
            Some(s) if s.generation == session.generation => return false,
            Some(_) => self.clear_peer(session.peer),
            None => {}
        }
        if self.sessions.len() < MAX_SESSIONS {
            self.sessions
                .insert(session.peer, SessionState::new(session.generation, now));
            return true;
        }
        false
    }

    fn sync_confirmed_wave2_sessions(&self) {
        let count = if self.local_caps == 0 {
            0
        } else {
            self.sessions
                .values()
                .filter(|state| state.is_wave2_confirmed(self.local_caps))
                .count()
        };
        self.confirmed_wave2_sessions
            .store(count, Ordering::Release);
    }

    /// Lock-free shared counter of active sessions with confirmed mutual Wave 2
    /// capabilities, read by background flusher ticks without acquiring the
    /// `KeyCache` mutex.
    pub(crate) fn confirmed_wave2_sessions_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.confirmed_wave2_sessions)
    }

    fn clear_peer(&mut self, peer: PeerId) {
        self.sessions.remove(&peer);
        let keys: Vec<_> = self
            .pending
            .keys()
            .copied()
            .filter(|(p, _, _)| *p == peer)
            .collect();
        for key in keys {
            self.remove_pending(&key);
        }
        let ack_keys: Vec<_> = self
            .acknowledged
            .iter()
            .filter_map(|(key, _)| (key.0 == peer).then_some(*key))
            .collect();
        for key in ack_keys {
            self.acknowledged.pop(&key);
        }
        self.forget_announced_inbound(peer);
        self.sync_confirmed_wave2_sessions();
    }

    /// Forget which keys we have acknowledged to `peer`, so that its next
    /// full-key frame is acknowledged again.
    fn forget_announced_inbound(&mut self, peer: PeerId) {
        let inbound_keys: Vec<_> = self
            .announced_inbound
            .iter()
            .filter_map(|(key, _)| (key.0 == peer).then_some(*key))
            .collect();
        for key in inbound_keys {
            self.announced_inbound.pop(&key);
        }
    }

    pub(crate) fn forget_stale(&mut self, session: AuthenticatedSession) {
        if self
            .sessions
            .get(&session.peer)
            .is_some_and(|state| state.generation == session.generation)
        {
            self.clear_peer(session.peer);
        }
    }

    pub(crate) fn supports_ref(&mut self, session: AuthenticatedSession, signer: PeerId) -> bool {
        self.supports_ref_key(session, KeyRef::transport_peer_v2(signer))
    }

    pub(crate) fn supports_ref_key(
        &mut self,
        session: AuthenticatedSession,
        signer: KeyRef,
    ) -> bool {
        let domain_ok = signer.domain == KeyDomain::TransportPeerV2
            || self.supports_cap(session, CAP_KEY_DOMAIN_V1);
        domain_ok
            && self.sessions.get(&session.peer).is_some_and(|state| {
                state.generation == session.generation && state.hello_sent && state.hello_received
            })
            && self
                .acknowledged
                .get(&(session.peer, session.generation, signer))
                .is_some()
    }

    pub(crate) fn supports_v3(&self, session: AuthenticatedSession) -> bool {
        self.sessions.get(&session.peer).is_some_and(|state| {
            state.generation == session.generation && state.hello_sent && state.hello_received
        })
    }

    pub(crate) fn set_local_caps(&mut self, caps: u64) {
        self.local_caps = caps;
        self.sync_confirmed_wave2_sessions();
    }

    pub(crate) fn local_caps(&self) -> u64 {
        self.local_caps
    }

    /// True iff `session` has completed confirmed mutual `Hello` +
    /// `Capabilities` on this exact session generation (the remote peer has
    /// advertised `cap` AND explicitly echoed our exact `local_caps` back in
    /// `acked_peer_flags`). Use this for ALL outbound Wave 2 egress decisions.
    ///
    /// While a peer that lost its state is resyncing, only
    /// `CAP_CONTENT_BOUND_MSG_ID` stays available: signed IHAVEs may still
    /// name v3 ids, but nothing goes out in a form the peer would reject for
    /// lack of a confirmed session.
    pub(crate) fn supports_cap(&self, session: AuthenticatedSession, cap: u64) -> bool {
        cap != 0
            && self.sessions.get(&session.peer).is_some_and(|state| {
                state.generation == session.generation
                    && state.hello_sent
                    && state.hello_received
                    && state.caps_received
                    && (state.peer_acked_our_caps
                        || (state.peer_resyncing() && cap == CAP_CONTENT_BOUND_MSG_ID))
                    && (self.local_caps & state.peer_caps & cap) == cap
            })
    }

    /// True iff `session` has completed mutual `Hello` and we have received
    /// the peer's `Capabilities` advertising `cap` on this exact session
    /// generation (even if our peer's echo of our own ack is still in flight).
    /// Use this for inbound Wave 2 ingress admission so a 1-RTT ack race or
    /// lost reverse ack never rejects valid Wave 2 frames from an already-confirmed peer.
    pub(crate) fn can_accept_cap(&self, session: AuthenticatedSession, cap: u64) -> bool {
        cap != 0
            && self.sessions.get(&session.peer).is_some_and(|state| {
                state.generation == session.generation
                    && state.hello_sent
                    && state.hello_received
                    && state.caps_received
                    && (self.local_caps & state.peer_caps & cap) == cap
            })
    }

    /// Fast lock-free check for whether at least one active session has
    /// confirmed mutual Wave 2 capabilities.
    #[cfg(test)]
    pub(crate) fn has_any_wave2_peer(&self) -> bool {
        self.confirmed_wave2_sessions.load(Ordering::Acquire) > 0
    }

    /// Record a peer's `Control::Capabilities` advertisement (and optional
    /// confirmation echo of our `local_caps`) for `session`.
    /// Capabilities are immutable per session generation: an identical repeat
    /// is idempotent, whereas a differing bitmask or mismatched echo on the
    /// same generation is rejected as malformed to eliminate mid-session
    /// protocol oscillation.
    ///
    /// Returns `true` when the peer has confirmed again after losing its
    /// session state, so adverts it may have rejected should be replayed.
    pub(crate) fn received_capabilities(
        &mut self,
        session: AuthenticatedSession,
        flags: u64,
        acked_peer_flags: Option<u64>,
    ) -> Result<bool> {
        let mut replay_adverts = false;
        if let Some(state) = self.sessions.get_mut(&session.peer) {
            if state.generation == session.generation {
                if state.caps_received {
                    ensure!(
                        state.peer_caps == flags,
                        "conflicting Wave 2 capability re-advertisement on same session"
                    );
                } else {
                    state.peer_caps = flags;
                    state.caps_received = true;
                }
                if let Some(acked) = acked_peer_flags {
                    ensure!(
                        acked == self.local_caps,
                        "mismatched Wave 2 capability confirmation on same session"
                    );
                    if !state.peer_acked_our_caps {
                        // Each confirmed episode earns a fresh retry budget,
                        // so repeated state loss stays recoverable.
                        state.caps_retries = 0;
                        state.caps_reprobes = 0;
                        state.caps_reack_count = 0;
                    }
                    state.peer_acked_our_caps = true;
                    state.handshake_hold_done = true;
                    replay_adverts = std::mem::take(&mut state.replay_adverts);
                }
                // A verified, adjacent-peer-signed `Control::Capabilities` is
                // only emitted by peers that support `Hello { key_ref_version: 1 }`.
                // Recording `hello_received` here avoids a permanent deadlock
                // when the peer's `Hello` on an independent QUIC uni stream was
                // dropped or reordered behind `Capabilities`.
                state.hello_received = true;
                if self.local_caps != 0 {
                    if !state.caps_ack_sent {
                        state.caps_ack_queued = true;
                    } else if acked_peer_flags.is_none() {
                        // Peer resent an unacknowledged Capabilities frame,
                        // indicating our earlier confirmation echo was lost.
                        state.queue_caps_reack();
                    }
                }
            }
        }
        self.sync_confirmed_wave2_sessions();
        Ok(replay_adverts)
    }

    /// Free zero-byte heal (P1.5): an authenticated unsigned `SGCB` batch can
    /// only be emitted by a peer whose own `supports_cap(CAP_UNSIGNED_CONTROL_V1)`
    /// is true (meaning it already holds our `Capabilities` and our echo).
    /// When we already hold its `Capabilities` flags and it is not resyncing,
    /// treat the authenticated batch as confirming our `Capabilities`.
    pub(crate) fn confirm_from_authenticated_control_batch(
        &mut self,
        session: AuthenticatedSession,
    ) -> bool {
        let mut newly_confirmed = false;
        if let Some(state) = self.sessions.get_mut(&session.peer) {
            if state.generation == session.generation
                && self.local_caps != 0
                && state.hello_sent
                && state.hello_received
                && state.caps_sent
                && state.caps_received
                && !state.peer_acked_our_caps
                && !state.peer_resyncing()
                && (self.local_caps & state.peer_caps & CAP_UNSIGNED_CONTROL_V1)
                    == CAP_UNSIGNED_CONTROL_V1
            {
                state.peer_acked_our_caps = true;
                state.caps_retries = 0;
                state.caps_reprobes = 0;
                state.caps_reack_count = 0;
                state.handshake_hold_done = true;
                newly_confirmed = true;
            }
        }
        if newly_confirmed {
            self.sync_confirmed_wave2_sessions();
        }
        newly_confirmed
    }

    pub(crate) fn is_session_wave2_confirmed(&self, session: AuthenticatedSession) -> bool {
        self.sessions.get(&session.peer).is_some_and(|state| {
            state.generation == session.generation && state.is_wave2_confirmed(self.local_caps)
        })
    }

    /// Remaining once-per-generation handshake hold duration while
    /// `hello_sent && !wave2_confirmed`.
    pub(crate) fn handshake_hold_remaining(
        &mut self,
        session: AuthenticatedSession,
        hold_duration: Duration,
        now: Instant,
    ) -> Option<Duration> {
        if self.local_caps == 0 {
            return None;
        }
        let state = self.sessions.get_mut(&session.peer)?;
        if state.generation != session.generation
            || state.handshake_hold_done
            || !state.hello_sent
            || state.is_wave2_confirmed(self.local_caps)
        {
            return None;
        }
        if state
            .hello_first_sent_at
            .is_some_and(|t0| now.saturating_duration_since(t0) > HANDSHAKE_HOLD_SESSION_CUTOFF)
        {
            state.handshake_hold_done = true;
            return None;
        }
        let deadline = *state
            .handshake_hold_until
            .get_or_insert(now + hold_duration);
        if now < deadline {
            Some(deadline - now)
        } else {
            state.handshake_hold_done = true;
            None
        }
    }

    pub(crate) fn close_handshake_hold_if_due(&mut self, peer: PeerId, now: Instant) {
        if let Some(state) = self.sessions.get_mut(&peer) {
            if state.handshake_hold_until.is_some_and(|until| now >= until)
                || state.is_wave2_confirmed(self.local_caps)
            {
                state.handshake_hold_done = true;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn close_handshake_hold(&mut self, peer: PeerId) {
        if let Some(state) = self.sessions.get_mut(&peer) {
            state.handshake_hold_done = true;
        }
    }

    pub(crate) fn can_send_unsigned_key_control(
        &self,
        session: AuthenticatedSession,
        control: &Control,
    ) -> bool {
        if matches!(control, Control::Hello { .. }) {
            return false;
        }
        let Some(state) = self.sessions.get(&session.peer) else {
            return false;
        };
        if matches!(control, Control::Capabilities { .. }) && state.replay_adverts {
            return false;
        }
        self.supports_cap(session, UNSIGNED_KEY_CONTROL_CAPS)
    }

    pub(crate) fn diagnose_unsigned_cap_miss(
        &self,
        session: AuthenticatedSession,
        cap: u64,
    ) -> Option<crate::ingress_meters::SignedControlReason> {
        use crate::ingress_meters::SignedControlReason;
        if self.supports_cap(session, cap) {
            return None;
        }
        let Some(state) = self.sessions.get(&session.peer) else {
            return Some(SignedControlReason::NoSession);
        };
        if state.generation != session.generation {
            return Some(SignedControlReason::GenerationMismatch);
        }
        if !(state.hello_sent && state.hello_received) {
            return Some(SignedControlReason::NoHello);
        }
        if !state.caps_received {
            return Some(SignedControlReason::CapsMissing);
        }
        if !state.peer_acked_our_caps {
            return Some(SignedControlReason::CapsUnacked);
        }
        Some(SignedControlReason::CapBitAbsent)
    }

    pub(crate) fn received_hello(&mut self, session: AuthenticatedSession) {
        if let Some(state) = self.sessions.get_mut(&session.peer) {
            if state.generation == session.generation {
                // A Hello alone is not evidence that the peer speaks
                // Capabilities, so it must not trigger a second probe.
                state.hello_received = true;
                let repeated = std::mem::replace(&mut state.hello_frame_received, true);
                // This peer has already sent Capabilities, so it is not a
                // legacy or Wave 2-disabled peer. A Hello after our
                // confirmation echo means it may have lost its session state,
                // which only another echo can rebuild.
                if self.local_caps != 0 && state.caps_received && state.caps_ack_sent {
                    if state.peer_acked_our_caps {
                        state.replay_adverts = true;
                        // A first Hello may just be reordered behind
                        // Capabilities, so it only earns an echo. If a retried
                        // Hello arrives this late instead, our Capabilities
                        // retries restore the session.
                        if repeated {
                            state.peer_acked_our_caps = false;
                        }
                    }
                    state.queue_caps_reack();
                    self.forget_announced_inbound(session.peer);
                }
            }
        }
        self.sync_confirmed_wave2_sessions();
    }

    pub(crate) fn acknowledge(&mut self, session: AuthenticatedSession, keys: &[PeerId]) {
        let refs: Vec<KeyRef> = keys
            .iter()
            .copied()
            .map(KeyRef::transport_peer_v2)
            .collect();
        self.acknowledge_refs(session, &refs);
    }

    pub(crate) fn acknowledge_refs(&mut self, session: AuthenticatedSession, keys: &[KeyRef]) {
        if self
            .sessions
            .get(&session.peer)
            .is_some_and(|s| s.generation == session.generation)
        {
            for key in keys {
                self.acknowledged
                    .put((session.peer, session.generation, *key), ());
            }
        }
    }

    pub(crate) fn note_verified_key(
        &mut self,
        key_id: PeerId,
        key: Vec<u8>,
        session: Option<AuthenticatedSession>,
    ) {
        let _ = self.note_verified_key_ref(KeyRef::transport_peer_v2(key_id), key, session);
    }

    pub(crate) fn note_verified_key_ref(
        &mut self,
        key_ref: KeyRef,
        key: Vec<u8>,
        session: Option<AuthenticatedSession>,
    ) -> bool {
        if !key_ref.matches(&key) {
            self.stats.hash_mismatches = self.stats.hash_mismatches.saturating_add(1);
            return false;
        }
        if self
            .resolved
            .get(&key_ref)
            .is_none_or(|existing| existing.as_ref() != key.as_slice())
        {
            if !self.resolved.contains(&key_ref) && self.resolved.len() == self.resolved.cap().get()
            {
                self.stats.cache_evictions = self.stats.cache_evictions.saturating_add(1);
            }
            self.resolved.put(key_ref, Arc::from(key));
        }
        self.queue_ack_for_session(key_ref, session);
        true
    }

    /// Wave 1 (#136): queue an Ack on the pre-verify duplicate path ONLY when
    /// `key_id` is already resolved in the verified key cache and `key` matches
    /// byte-for-byte. Never inserts an unverified key into `resolved` and never
    /// spends ML-DSA verification CPU.
    pub(crate) fn note_duplicate_known_key(
        &mut self,
        key_id: PeerId,
        key: &[u8],
        session: Option<AuthenticatedSession>,
    ) {
        self.note_duplicate_known_key_ref(KeyRef::transport_peer_v2(key_id), key, session);
    }

    pub(crate) fn note_duplicate_known_key_ref(
        &mut self,
        key_ref: KeyRef,
        key: &[u8],
        session: Option<AuthenticatedSession>,
    ) {
        if key.len() != KEY_BYTES {
            return;
        }
        let Some(cached) = self.resolved.peek(&key_ref) else {
            return;
        };
        if cached.as_ref() != key {
            return;
        }
        self.queue_ack_for_session(key_ref, session);
    }

    fn queue_ack_for_session(&mut self, key_ref: KeyRef, session: Option<AuthenticatedSession>) {
        if let Some(session) = session {
            if key_ref.domain != KeyDomain::TransportPeerV2
                && self.sessions.get(&session.peer).is_some_and(|state| {
                    state.generation == session.generation
                        && ((self.local_caps & CAP_KEY_DOMAIN_V1) == 0
                            || (state.caps_received && (state.peer_caps & CAP_KEY_DOMAIN_V1) == 0))
                })
            {
                return;
            }
            let announcement = (session.peer, session.generation, key_ref);
            let novel = !self.announced_inbound.contains(&announcement);
            self.announced_inbound.put(announcement, ());
            if let Some(state) = self.sessions.get_mut(&session.peer) {
                if state.generation == session.generation
                    && novel
                    && state.queued_acks.len() < MAX_QUEUED_IDS_PER_SESSION
                {
                    state.queued_acks.insert(key_ref);
                }
            }
        }
    }

    /// Accept one response entry for `session`, returning `Some(newly_inserted)`
    /// when matched to an outstanding request or `None` when unsolicited/invalid.
    pub(crate) fn note_response_key_ref(
        &mut self,
        session: AuthenticatedSession,
        key_ref: KeyRef,
        key: Vec<u8>,
    ) -> Option<bool> {
        if !self
            .pending
            .contains_key(&(session.peer, session.generation, key_ref))
        {
            self.stats.unsolicited_response_keys =
                self.stats.unsolicited_response_keys.saturating_add(1);
            return None;
        }
        let existed = self.resolved.contains(&key_ref);
        self.note_verified_key_ref(key_ref, key, None)
            .then_some(!existed)
    }

    pub(crate) fn remove_unverified_ref(&mut self, key_ref: KeyRef) {
        self.resolved.pop(&key_ref);
    }

    /// Count an inbound reference frame for a topic the local registry marks
    /// Critical while the sender compressed it to a reference: the two
    /// priority tables disagreed. The frame still resolves through the
    /// ordinary cache path rather than being dropped.
    pub(crate) fn record_critical_ref_mismatch(&mut self) {
        self.stats.critical_ref_mismatches = self.stats.critical_ref_mismatches.saturating_add(1);
    }

    pub(crate) fn lookup(&mut self, key_id: PeerId) -> Option<Vec<u8>> {
        self.lookup_arc_counted(KeyRef::transport_peer_v2(key_id))
            .map(|k| k.to_vec())
    }

    pub(crate) fn lookup_arc_counted(&mut self, key_ref: KeyRef) -> Option<Arc<[u8]>> {
        let key = self.resolved.get(&key_ref).cloned();
        if key.is_some() {
            self.stats.cache_hits = self.stats.cache_hits.saturating_add(1);
        } else {
            self.stats.cache_misses = self.stats.cache_misses.saturating_add(1);
        }
        key
    }

    /// Share an existing verified `Arc<[u8]>` public-key allocation without
    /// mutating hit/miss stats (used by `CachedMessage` for verbatim repair).
    pub(crate) fn lookup_arc(&self, key_id: PeerId) -> Option<Arc<[u8]>> {
        self.lookup_arc_ref(KeyRef::transport_peer_v2(key_id))
    }

    pub(crate) fn lookup_arc_ref(&self, key_ref: KeyRef) -> Option<Arc<[u8]>> {
        self.resolved.peek(&key_ref).cloned()
    }

    pub(crate) fn contains_ref(&self, key_ref: KeyRef) -> bool {
        self.resolved.contains(&key_ref)
    }

    #[cfg(test)]
    pub(crate) fn evict_key(&mut self, key_id: PeerId) {
        self.evict_key_ref(KeyRef::transport_peer_v2(key_id));
    }

    #[cfg(test)]
    pub(crate) fn evict_key_ref(&mut self, key_ref: KeyRef) {
        self.resolved.pop(&key_ref);
    }

    pub(crate) fn queue_miss(
        &mut self,
        session: AuthenticatedSession,
        key_id: PeerId,
        bytes: Bytes,
        now: Instant,
    ) -> bool {
        self.queue_miss_ref(session, KeyRef::transport_peer_v2(key_id), bytes, now)
    }

    pub(crate) fn queue_miss_ref(
        &mut self,
        session: AuthenticatedSession,
        key_ref: KeyRef,
        bytes: Bytes,
        now: Instant,
    ) -> bool {
        self.expire(now);
        if key_ref.domain != KeyDomain::TransportPeerV2 {
            let domain_possible = self.sessions.get(&session.peer).is_some_and(|state| {
                state.generation == session.generation
                    && (self.local_caps & CAP_KEY_DOMAIN_V1) != 0
                    && (!state.caps_received || (state.peer_caps & CAP_KEY_DOMAIN_V1) != 0)
            });
            if !domain_possible {
                return false;
            }
        }
        let peer_frames = self
            .pending
            .iter()
            .filter(|((p, g, _), _)| *p == session.peer && *g == session.generation)
            .map(|(_, v)| v.frames.len())
            .sum::<usize>();
        let peer_bytes = self
            .pending
            .iter()
            .filter(|((p, g, _), _)| *p == session.peer && *g == session.generation)
            .flat_map(|(_, v)| v.frames.iter())
            .map(|f| f.bytes.len())
            .sum::<usize>();
        if peer_frames >= MAX_PENDING_PER_SESSION
            || peer_bytes.saturating_add(bytes.len()) > MAX_PENDING_BYTES_PER_SESSION
        {
            self.stats.pending_peer_limit_drops =
                self.stats.pending_peer_limit_drops.saturating_add(1);
            return false;
        }
        if self.pending_frames >= MAX_PENDING_GLOBAL
            || self.pending_bytes.saturating_add(bytes.len()) > MAX_PENDING_BYTES_GLOBAL
        {
            self.stats.pending_global_limit_drops =
                self.stats.pending_global_limit_drops.saturating_add(1);
            return false;
        }
        let entry = self
            .pending
            .entry((session.peer, session.generation, key_ref))
            .or_default();
        if !entry.requested {
            if let Some(state) = self.sessions.get_mut(&session.peer) {
                if state.generation == session.generation
                    && state.queued_requests.len() < MAX_QUEUED_IDS_PER_SESSION
                {
                    state.queued_requests.insert(key_ref);
                    entry.requested = true;
                }
            }
        }
        if !entry.requested {
            self.stats.pending_peer_limit_drops =
                self.stats.pending_peer_limit_drops.saturating_add(1);
            return false;
        }
        entry.frames.push_back(PendingFrame {
            bytes: bytes.clone(),
            received_at: now,
        });
        self.pending_frames += 1;
        self.pending_bytes += bytes.len();
        self.stats.pending_frames_high_water = self
            .stats
            .pending_frames_high_water
            .max(self.pending_frames);
        self.stats.pending_bytes_high_water =
            self.stats.pending_bytes_high_water.max(self.pending_bytes);
        true
    }

    #[cfg(test)]
    pub(crate) fn take_pending(
        &mut self,
        session: AuthenticatedSession,
        key_id: PeerId,
    ) -> Vec<Bytes> {
        self.take_pending_ref(session, KeyRef::transport_peer_v2(key_id))
    }

    pub(crate) fn take_pending_ref(
        &mut self,
        session: AuthenticatedSession,
        key_ref: KeyRef,
    ) -> Vec<Bytes> {
        let key = (session.peer, session.generation, key_ref);
        self.remove_pending(&key)
            .map(|v| v.frames.into_iter().map(|f| f.bytes).collect())
            .unwrap_or_default()
    }

    fn remove_pending(&mut self, key: &(PeerId, u64, KeyRef)) -> Option<PendingKey> {
        let entry = self.pending.remove(key)?;
        self.pending_frames = self.pending_frames.saturating_sub(entry.frames.len());
        self.pending_bytes = self
            .pending_bytes
            .saturating_sub(entry.frames.iter().map(|f| f.bytes.len()).sum::<usize>());
        Some(entry)
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        let keys: Vec<_> = self.pending.keys().copied().collect();
        for key in keys {
            let mut empty = false;
            let mut timed_out_for_session = 0u64;
            if let Some(entry) = self.pending.get_mut(&key) {
                while entry.frames.front().is_some_and(|frame| {
                    now.saturating_duration_since(frame.received_at) >= PENDING_TTL
                }) {
                    if let Some(frame) = entry.frames.pop_front() {
                        self.pending_frames = self.pending_frames.saturating_sub(1);
                        self.pending_bytes = self.pending_bytes.saturating_sub(frame.bytes.len());
                        self.stats.pending_timeouts = self.stats.pending_timeouts.saturating_add(1);
                        timed_out_for_session = timed_out_for_session.saturating_add(1);
                    }
                }
                empty = entry.frames.is_empty();
            }
            if timed_out_for_session > 0 {
                if let Some(state) = self.sessions.get_mut(&key.0) {
                    if state.generation == key.1 {
                        state.pending_timeouts =
                            state.pending_timeouts.saturating_add(timed_out_for_session);
                    }
                }
            }
            if empty {
                self.pending.remove(&key);
                if let Some(state) = self.sessions.get_mut(&key.0) {
                    if state.generation == key.1 {
                        state.queued_requests.remove(&key.2);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn session_pending_timeouts(&self, session: AuthenticatedSession) -> u64 {
        self.sessions
            .get(&session.peer)
            .filter(|state| state.generation == session.generation)
            .map_or(0, |state| state.pending_timeouts)
    }

    pub(crate) fn queue_responses(&mut self, session: AuthenticatedSession, ids: &[PeerId]) {
        let refs: Vec<KeyRef> = ids.iter().copied().map(KeyRef::transport_peer_v2).collect();
        self.queue_response_refs(session, &refs);
    }

    pub(crate) fn queue_response_refs(&mut self, session: AuthenticatedSession, ids: &[KeyRef]) {
        if let Some(state) = self.sessions.get_mut(&session.peer) {
            if state.generation == session.generation {
                for id in ids {
                    if self.resolved.contains(id)
                        && state.queued_responses.len() < MAX_QUEUED_IDS_PER_SESSION
                    {
                        state.queued_responses.insert(*id);
                    }
                }
            }
        }
    }

    pub(crate) fn next_control(
        &mut self,
        session: AuthenticatedSession,
        now: Instant,
    ) -> Option<Control> {
        self.expire(now);
        let supports_domain = self.supports_cap(session, CAP_KEY_DOMAIN_V1);
        let state = self.sessions.get_mut(&session.peer)?;
        if state.generation != session.generation {
            return None;
        }
        if !state.hello_sent {
            if state.hello_pending {
                return None;
            }
            if !state.consume_token(now) {
                return None;
            }
            state.hello_pending = true;
            state.hello_first_sent_at.get_or_insert(now);
            state.hello_last_sent_at = Some(now);
            return Some(Control::Hello { key_ref_version: 1 });
        }
        if !state.hello_received {
            if !state.hello_pending
                && state.hello_retries < MAX_HANDSHAKE_RETRIES
                && state.hello_last_sent_at.is_some_and(|last| {
                    now.saturating_duration_since(last)
                        >= handshake_retry_delay(state.hello_retries)
                })
                && state.consume_token(now)
            {
                state.hello_pending = true;
                state.hello_retries = state.hello_retries.saturating_add(1);
                state.hello_last_sent_at = Some(now);
                return Some(Control::Hello { key_ref_version: 1 });
            }
            return None;
        }
        if has_eligible_refs(&state.queued_requests, supports_domain) {
            if !state.consume_token(now) {
                return None;
            }
            let keys = take_refs(&mut state.queued_requests, supports_domain);
            self.stats.requests = self.stats.requests.saturating_add(1);
            if keys.iter().all(|k| k.domain == KeyDomain::TransportPeerV2) {
                return Some(Control::Request {
                    key_ids: keys.into_iter().map(|k| PeerId::new(k.id)).collect(),
                });
            }
            return Some(Control::DomainRequest { keys });
        }
        if has_eligible_refs(&state.queued_responses, supports_domain) {
            state.queued_responses.retain(|k| self.resolved.contains(k));
            if has_eligible_refs(&state.queued_responses, supports_domain) {
                if !state.consume_token(now) {
                    return None;
                }
                let keys = take_refs(&mut state.queued_responses, supports_domain);
                let entries: Vec<(KeyRef, Vec<u8>)> = keys
                    .into_iter()
                    .filter_map(|id| self.resolved.get(&id).map(|key| (id, key.to_vec())))
                    .collect();
                if entries.is_empty() {
                    return None;
                }
                self.stats.responses = self.stats.responses.saturating_add(1);
                if entries
                    .iter()
                    .all(|(k, _)| k.domain == KeyDomain::TransportPeerV2)
                {
                    return Some(Control::Response {
                        entries: entries
                            .into_iter()
                            .map(|(k, v)| (PeerId::new(k.id), v))
                            .collect(),
                    });
                }
                return Some(Control::DomainResponse { entries });
            }
        }
        if has_eligible_refs(&state.queued_acks, supports_domain) {
            if !state.consume_token(now) {
                return None;
            }
            let keys = take_refs(&mut state.queued_acks, supports_domain);
            if keys.iter().all(|k| k.domain == KeyDomain::TransportPeerV2) {
                return Some(Control::Ack {
                    key_ids: keys.into_iter().map(|k| PeerId::new(k.id)).collect(),
                });
            }
            return Some(Control::DomainAck { keys });
        }
        if self.local_caps != 0 && state.caps_ack_queued && !state.caps_ack_pending {
            if !state.consume_token(now) {
                return None;
            }
            state.caps_ack_pending = true;
            state.caps_last_sent_at = Some(now);
            return Some(Control::Capabilities {
                flags: self.local_caps,
                acked_peer_flags: Some(state.peer_caps),
            });
        }
        if self.local_caps != 0 && !state.caps_sent && !state.caps_pending {
            if !state.consume_token(now) {
                return None;
            }
            state.caps_pending = true;
            state.caps_last_sent_at = Some(now);
            return Some(Control::Capabilities {
                flags: self.local_caps,
                acked_peer_flags: None,
            });
        }
        if self.local_caps != 0
            && state.caps_sent
            && !state.peer_acked_our_caps
            && !state.hello_pending
            && !state.caps_pending
            && !state.caps_ack_pending
        {
            // Until the peer has sent Capabilities it may be a genuine legacy
            // peer: keep fast retries on Hello (`1, 2, 4, 8 s`) so a peer that
            // lost our first Hello unblocks without extra Capabilities probes.
            let probe_hello = !state.caps_received;
            let retries = if probe_hello {
                state.hello_retries
            } else {
                state.caps_retries
            };
            let last_sent = state.hello_last_sent_at.max(state.caps_last_sent_at);
            if retries < MAX_HANDSHAKE_RETRIES {
                let due = last_sent.is_some_and(|last| {
                    now.saturating_duration_since(last) >= handshake_retry_delay(retries)
                });
                if !due || !state.consume_token(now) {
                    return None;
                }
                if probe_hello {
                    state.hello_pending = true;
                    state.hello_retries = state.hello_retries.saturating_add(1);
                    state.hello_last_sent_at = Some(now);
                    return Some(Control::Hello { key_ref_version: 1 });
                }
                state.caps_retries = state.caps_retries.saturating_add(1);
                state.caps_last_sent_at = Some(now);
                // The first retry repeats our confirmation echo, which heals a
                // lost echo even against an unmodified peer. Later retries send
                // `acked_peer_flags: None`, which asks a retry-aware peer to
                // repeat its own echo.
                let acked_peer_flags = (state.caps_retries == 1).then_some(state.peer_caps);
                if acked_peer_flags.is_some() {
                    state.caps_ack_pending = true;
                } else {
                    state.caps_pending = true;
                }
                return Some(Control::Capabilities {
                    flags: self.local_caps,
                    acked_peer_flags,
                });
            }
            // After fast retries, peers that proved key-ref support (`hello_sent`
            // and `hello_received`) receive at most three spaced re-probes (`+60 s`,
            // `+10 min`, `+1 h`) with `acked_peer_flags: None`, then stop permanently.
            if state.hello_sent
                && state.hello_received
                && usize::from(state.caps_reprobes) < CAPS_REPROBE_DELAYS.len()
            {
                let delay = CAPS_REPROBE_DELAYS[usize::from(state.caps_reprobes)];
                let due =
                    last_sent.is_some_and(|last| now.saturating_duration_since(last) >= delay);
                if due && state.consume_token(now) {
                    state.caps_reprobes = state.caps_reprobes.saturating_add(1);
                    state.caps_pending = true;
                    state.caps_last_sent_at = Some(now);
                    return Some(Control::Capabilities {
                        flags: self.local_caps,
                        acked_peer_flags: None,
                    });
                }
            }
        }
        None
    }

    pub(crate) fn control_result(
        &mut self,
        session: AuthenticatedSession,
        control: &Control,
        sent: bool,
    ) {
        let Some(state) = self.sessions.get_mut(&session.peer) else {
            return;
        };
        if state.generation != session.generation {
            return;
        }
        match control {
            Control::Hello { .. } => {
                state.hello_pending = false;
                if sent {
                    state.hello_sent = true;
                }
            }
            Control::Capabilities {
                acked_peer_flags: Some(_),
                ..
            } => {
                state.caps_ack_pending = false;
                if sent {
                    state.caps_ack_sent = true;
                    state.caps_ack_queued = false;
                    state.caps_sent = true;
                }
            }
            Control::Capabilities {
                acked_peer_flags: None,
                ..
            } => {
                state.caps_pending = false;
                if sent {
                    state.caps_sent = true;
                }
            }
            Control::Ack { key_ids } if !sent => {
                for id in key_ids {
                    if state.queued_acks.len() < MAX_QUEUED_IDS_PER_SESSION {
                        state.queued_acks.insert(KeyRef::transport_peer_v2(*id));
                    }
                }
            }
            Control::Request { key_ids } if !sent => {
                for id in key_ids {
                    if state.queued_requests.len() < MAX_QUEUED_IDS_PER_SESSION {
                        state.queued_requests.insert(KeyRef::transport_peer_v2(*id));
                    }
                }
            }
            Control::Response { entries } if !sent => {
                for (id, _) in entries {
                    if state.queued_responses.len() < MAX_QUEUED_IDS_PER_SESSION {
                        state
                            .queued_responses
                            .insert(KeyRef::transport_peer_v2(*id));
                    }
                }
            }
            Control::DomainAck { keys } if !sent => {
                for key in keys {
                    if state.queued_acks.len() < MAX_QUEUED_IDS_PER_SESSION {
                        state.queued_acks.insert(*key);
                    }
                }
            }
            Control::DomainRequest { keys } if !sent => {
                for key in keys {
                    if state.queued_requests.len() < MAX_QUEUED_IDS_PER_SESSION {
                        state.queued_requests.insert(*key);
                    }
                }
            }
            Control::DomainResponse { entries } if !sent => {
                for (key, _) in entries {
                    if state.queued_responses.len() < MAX_QUEUED_IDS_PER_SESSION {
                        state.queued_responses.insert(*key);
                    }
                }
            }
            _ => {}
        }
        self.sync_confirmed_wave2_sessions();
    }

    pub(crate) fn sessions(&self) -> Vec<AuthenticatedSession> {
        self.sessions
            .iter()
            .map(|(peer, state)| AuthenticatedSession {
                peer: *peer,
                generation: state.generation,
            })
            .collect()
    }

    pub(crate) fn record_outbound(&mut self, reference: bool, bytes: usize) {
        if reference {
            self.stats.ref_out_frames = self.stats.ref_out_frames.saturating_add(1);
            self.stats.ref_out_bytes = self.stats.ref_out_bytes.saturating_add(bytes as u64);
        } else {
            self.stats.full_out_frames = self.stats.full_out_frames.saturating_add(1);
            self.stats.full_out_bytes = self.stats.full_out_bytes.saturating_add(bytes as u64);
        }
    }
    pub(crate) fn record_inbound(&mut self, reference: bool, bytes: usize) {
        if reference {
            self.stats.ref_in_frames = self.stats.ref_in_frames.saturating_add(1);
            self.stats.ref_in_bytes = self.stats.ref_in_bytes.saturating_add(bytes as u64);
        } else {
            self.stats.full_in_frames = self.stats.full_in_frames.saturating_add(1);
            self.stats.full_in_bytes = self.stats.full_in_bytes.saturating_add(bytes as u64);
        }
    }
    pub(crate) fn malformed_control(&mut self) {
        self.stats.malformed_controls = self.stats.malformed_controls.saturating_add(1);
    }
    pub(crate) fn hash_mismatch(&mut self) {
        self.stats.hash_mismatches = self.stats.hash_mismatches.saturating_add(1);
    }
    pub(crate) fn replay_result(&mut self, success: bool) {
        if success {
            self.stats.replay_success = self.stats.replay_success.saturating_add(1);
        } else {
            self.stats.replay_failure = self.stats.replay_failure.saturating_add(1);
        }
    }
}

fn has_eligible_refs(ids: &HashSet<KeyRef>, allow_non_transport: bool) -> bool {
    ids.iter()
        .any(|key| allow_non_transport || key.domain == KeyDomain::TransportPeerV2)
}

fn take_refs(ids: &mut HashSet<KeyRef>, allow_non_transport: bool) -> Vec<KeyRef> {
    let batch: Vec<_> = ids
        .iter()
        .filter(|key| allow_non_transport || key.domain == KeyDomain::TransportPeerV2)
        .take(MAX_CONTROL_ITEMS)
        .copied()
        .collect();
    for id in &batch {
        ids.remove(id);
    }
    batch
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use saorsa_gossip_types::{MessageHeader, MessageKind};

    fn session(id: u8, generation: u64) -> AuthenticatedSession {
        AuthenticatedSession {
            peer: PeerId::new([id; 32]),
            generation,
        }
    }

    fn sample_message() -> GossipMessage {
        let payload = Bytes::from_static(b"wire payload");
        let mut header = MessageHeader::new(TopicId::new([7; 32]), MessageKind::Eager, 10);
        header.msg_id = [4; 32];
        header.seal_payload_hash(Some(&payload));
        GossipMessage {
            header,
            payload: Some(payload),
            signature: vec![9; SIGNATURE_BYTES],
            public_key: vec![3; KEY_BYTES],
        }
    }

    #[test]
    fn v3_full_and_ref_round_trip_and_reject_malformed_material() {
        let message = sample_message();
        let legacy = postcard::to_stdvec(&message).expect("legacy frame");
        let full = encode(&message, false).expect("full frame");
        let reference = encode(&message, true).expect("reference frame");
        assert!(full.len() > legacy.len());
        assert_eq!(
            legacy.len() - reference.len(),
            KEY_BYTES + 2 - WIRE_MARKER.len() - 32 - 1
        );
        assert!(matches!(
            decode(&full).expect("full decode"),
            Decoded::Full(_, _)
        ));
        assert!(matches!(
            decode(&reference).expect("reference decode"),
            Decoded::Ref(_, _)
        ));
        assert!(decode(&reference[..reference.len() - 1]).is_err());
        let mut trailing = full.to_vec();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
        let mut bad_tag = full.to_vec();
        let tag_offset = WIRE_MARKER.len()
            + postcard::to_stdvec(&(&message.header, &message.payload, &message.signature))
                .expect("prefix")
                .len();
        bad_tag[tag_offset] = 0xff;
        assert!(decode(&bad_tag).is_err());
        let mismatched = WireMessage {
            header: message.header.clone(),
            payload: message.payload.clone(),
            signature: message.signature.clone(),
            key: KeyMaterial::Full {
                key_id: PeerId::new([0; 32]),
                public_key: message.public_key.clone(),
            },
        };
        let mut wrong_id = WIRE_MARKER.to_vec();
        wrong_id.extend(postcard::to_stdvec(&mismatched).expect("frame"));
        assert!(decode(&wrong_id).is_err());
        let oversized = WireMessage {
            header: message.header.clone(),
            payload: message.payload.clone(),
            signature: message.signature.clone(),
            key: KeyMaterial::Full {
                key_id: PeerId::new([0; 32]),
                public_key: vec![0; KEY_BYTES + 1],
            },
        };
        let mut oversized_wire = WIRE_MARKER.to_vec();
        oversized_wire.extend(postcard::to_stdvec(&oversized).expect("frame"));
        assert!(decode(&oversized_wire)
            .unwrap_err()
            .to_string()
            .contains("public key size"));
        let mut bad_key = message.clone();
        bad_key.public_key.pop();
        assert!(encode(&bad_key, false).is_err());
        let mut bad_sig = message;
        bad_sig.signature.pop();
        assert!(encode(&bad_sig, true).is_err());
    }

    #[test]
    fn legacy_v1_v2_bytes_are_exact_and_round_trip() {
        let mut header = MessageHeader::new(TopicId::new([0; 32]), MessageKind::Eager, 10);
        header.msg_id = [1; 32];
        let message = GossipMessage {
            header,
            payload: Some(Bytes::from_static(&[5])),
            signature: vec![3, 4],
            public_key: vec![1, 2],
        };
        let mut expected_v1 = vec![1];
        expected_v1.extend([0; 32]);
        expected_v1.extend([1; 32]);
        expected_v1.extend([0, 0, 10, 1, 1, 5, 2, 3, 4, 2, 1, 2]);
        let v1 = postcard::to_stdvec(&message).expect("v1");
        assert_eq!(v1, expected_v1);
        let decoded: GossipMessage = postcard::from_bytes(&v1).expect("v1 decode");
        assert_eq!(postcard::to_stdvec(&decoded).expect("v1 reencode"), v1);

        let mut v2_message = message;
        v2_message
            .header
            .seal_payload_hash(v2_message.payload.as_deref());
        let mut expected_v2 = vec![2];
        expected_v2.extend([0; 32]);
        expected_v2.extend([1; 32]);
        expected_v2.extend([0, 0, 10, 1]);
        expected_v2.extend(blake3::hash(&[5]).as_bytes());
        expected_v2.extend([1, 1, 5, 2, 3, 4, 2, 1, 2]);
        let v2 = postcard::to_stdvec(&v2_message).expect("v2");
        assert_eq!(v2, expected_v2);
        let decoded: GossipMessage = postcard::from_bytes(&v2).expect("v2 decode");
        assert_eq!(postcard::to_stdvec(&decoded).expect("v2 reencode"), v2);
    }

    #[test]
    fn controls_pin_count_size_and_hash_bounds() {
        let ids = vec![PeerId::new([1; 32]); 32];
        assert!(encode_control(Control::Request {
            key_ids: ids.clone()
        })
        .is_ok());
        let mut too_many = ids;
        too_many.push(PeerId::new([2; 32]));
        assert!(encode_control(Control::Request { key_ids: too_many }).is_err());
        let key = vec![7; KEY_BYTES];
        let id = PeerId::from_pubkey(&key);
        let entries = vec![(id, key); 32];
        let payload =
            encode_control(Control::Response { entries }).expect("32 keys fit serialized cap");
        assert!(payload.len() <= MAX_KEY_CACHE_CONTROL_BYTES);
        assert!(decode_control(&payload).is_ok());
        assert!(decode_control(&vec![0; MAX_KEY_CACHE_CONTROL_BYTES + 1]).is_err());
        assert!(encode_control(Control::Response {
            entries: vec![(PeerId::new([0; 32]), vec![7; KEY_BYTES])]
        })
        .is_err());
        let bad_response = postcard::to_stdvec(&ControlPayload {
            magic: CONTROL_MAGIC,
            version: 1,
            body: Control::Response {
                entries: vec![(PeerId::new([0; 32]), vec![7; KEY_BYTES])],
            },
        })
        .expect("bad response encoding");
        assert!(decode_control(&bad_response)
            .unwrap_err()
            .to_string()
            .contains("hash mismatch"));

        let mut header = MessageHeader::new(control_topic(), MessageKind::Ping, 1);
        header.seal_payload_hash(None);
        let outer = |len| GossipMessage {
            header: header.clone(),
            payload: Some(Bytes::from(vec![0; len])),
            signature: vec![0; SIGNATURE_BYTES],
            public_key: vec![0; KEY_BYTES],
        };
        let at_cap = postcard::to_stdvec(&outer(MAX_KEY_CACHE_CONTROL_BYTES)).expect("outer");
        assert!(preflight_legacy_control(&at_cap).expect("exact cap"));
        let over_cap = postcard::to_stdvec(&outer(MAX_KEY_CACHE_CONTROL_BYTES + 1)).expect("outer");
        assert!(preflight_legacy_control(&over_cap).is_err());
    }

    #[test]
    fn hello_ack_and_reconnect_are_session_scoped() {
        let now = Instant::now();
        let mut cache = KeyCache::default();
        let first = session(1, 3);
        let author = PeerId::new([9; 32]);
        cache.observe_session(first, now);
        assert!(matches!(
            cache.next_control(first, now),
            Some(Control::Hello { .. })
        ));
        cache.control_result(first, &Control::Hello { key_ref_version: 1 }, true);
        cache.received_hello(first);
        assert!(!cache.supports_ref(first, author));
        cache.acknowledge(first, &[author]);
        assert!(cache.supports_ref(first, author));
        let next = session(1, 4);
        cache.observe_session(next, now);
        assert!(!cache.supports_v3(next));
        assert!(!cache.supports_ref(next, author));
        assert!(matches!(
            cache.next_control(next, now),
            Some(Control::Hello { .. })
        ));
    }

    #[test]
    fn failed_control_send_does_not_enable_refs_or_lose_request() {
        let now = Instant::now();
        let mut cache = KeyCache::default();
        let adjacent = session(1, 1);
        let author = PeerId::new([8; 32]);
        cache.observe_session(adjacent, now);
        let hello = cache.next_control(adjacent, now).expect("hello");
        cache.received_hello(adjacent);
        cache.acknowledge(adjacent, &[author]);
        assert!(!cache.supports_ref(adjacent, author));
        cache.control_result(adjacent, &hello, false);
        assert!(!cache.supports_v3(adjacent));
        let hello_retry = cache
            .next_control(adjacent, now + Duration::from_secs(1))
            .expect("hello retry");
        cache.control_result(adjacent, &hello_retry, true);
        assert!(cache.supports_ref(adjacent, author));

        assert!(cache.queue_miss(adjacent, author, Bytes::from_static(b"miss"), now));
        let request = cache
            .next_control(adjacent, now + Duration::from_secs(2))
            .expect("request");
        cache.control_result(adjacent, &request, false);
        assert!(matches!(
            cache.next_control(adjacent, now + Duration::from_secs(3)),
            Some(Control::Request { key_ids }) if key_ids == vec![author]
        ));
    }

    #[test]
    fn pending_miss_coalesces_request_and_expires_individual_frames() {
        let now = Instant::now();
        let mut cache = KeyCache::default();
        let session = session(1, 1);
        let author = PeerId::new([8; 32]);
        cache.observe_session(session, now);
        assert!(matches!(
            cache.next_control(session, now),
            Some(Control::Hello { .. })
        ));
        cache.control_result(session, &Control::Hello { key_ref_version: 1 }, true);
        cache.received_hello(session);
        for _ in 0..MAX_PENDING_PER_SESSION {
            assert!(cache.queue_miss(session, author, Bytes::from(vec![0; 1024]), now));
        }
        assert!(!cache.queue_miss(session, author, Bytes::from(vec![0; 1024]), now));
        assert!(
            matches!(cache.next_control(session, now), Some(Control::Request { key_ids }) if key_ids == vec![author])
        );
        // Drain the one-shot Wave 2 Capabilities advertisement; no second
        // Request is emitted while the miss is still pending.
        let caps = cache.next_control(session, now).expect("wave2 caps");
        assert!(matches!(caps, Control::Capabilities { .. }));
        cache.control_result(session, &caps, true);
        assert!(cache.next_control(session, now).is_none());
        cache.expire(now + PENDING_TTL);
        assert_eq!(cache.pending_frames, 0);
        assert_eq!(cache.stats.pending_timeouts, MAX_PENDING_PER_SESSION as u64);
        assert!(cache.take_pending(session, author).is_empty());
    }

    #[test]
    fn shared_control_bucket_sustains_wave1_burst_and_refill_rate() {
        let now = Instant::now();
        let mut cache = KeyCache::default();
        let session = session(1, 1);
        cache.observe_session(session, now);
        cache.received_hello(session);
        cache.note_verified_key(PeerId::new([1; 32]), vec![1; KEY_BYTES], None);
        let hello = cache.next_control(session, now).expect("hello");
        cache.control_result(session, &hello, true);
        // Remaining burst (CONTROL_BURST - 1 = 7) drains immediately in 1 RTT.
        for i in 2u8..9 {
            cache
                .sessions
                .get_mut(&session.peer)
                .expect("session")
                .queued_acks
                .insert(KeyRef::transport_peer_v2(PeerId::new([i; 32])));
            assert!(cache.next_control(session, now).is_some());
        }
        // Bucket is now empty until tokens refill at CONTROL_REFILL_PER_SEC (4/s).
        cache
            .sessions
            .get_mut(&session.peer)
            .expect("session")
            .queued_acks
            .insert(KeyRef::transport_peer_v2(PeerId::new([9; 32])));
        assert!(cache.next_control(session, now).is_none());
        assert!(cache
            .next_control(session, now + Duration::from_millis(250))
            .is_some());
    }

    #[test]
    fn duplicate_path_acks_known_verified_key_but_never_learns_unknown_key() {
        let now = Instant::now();
        let mut cache = KeyCache::default();
        let s1 = session(1, 1);
        let s2 = session(2, 1);
        cache.observe_session(s1, now);
        cache.observe_session(s2, now);
        for s in [s1, s2] {
            let hello = cache.next_control(s, now).expect("hello");
            cache.control_result(s, &hello, true);
            cache.received_hello(s);
            let caps = cache.next_control(s, now).expect("wave2 caps");
            assert!(matches!(caps, Control::Capabilities { .. }));
            cache.control_result(s, &caps, true);
        }

        let known_key = vec![0x42; KEY_BYTES];
        let known_id = PeerId::from_pubkey(&known_key);
        let unknown_key = vec![0x99; KEY_BYTES];
        let unknown_id = PeerId::from_pubkey(&unknown_key);

        // Learn known_key via verified frame on s1.
        cache.note_verified_key(known_id, known_key.clone(), Some(s1));

        // Duplicate on s2 carrying unknown_key must NOT learn or queue Ack.
        cache.note_duplicate_known_key(unknown_id, &unknown_key, Some(s2));
        assert!(cache.lookup(unknown_id).is_none());
        assert!(cache.next_control(s2, now).is_none());

        // Duplicate on s2 carrying mismatched bytes for known_id must NOT Ack.
        let mut forged = known_key.clone();
        forged[0] ^= 0xff;
        cache.note_duplicate_known_key(known_id, &forged, Some(s2));
        assert!(cache.next_control(s2, now).is_none());

        // Duplicate on s2 carrying exact verified known_key queues Ack for s2.
        cache.note_duplicate_known_key(known_id, &known_key, Some(s2));
        assert!(matches!(
            cache.next_control(s2, now),
            Some(Control::Ack { key_ids }) if key_ids == vec![known_id]
        ));
    }

    #[test]
    fn wave2_capabilities_are_mutual_immutable_per_generation_and_legacy_safe() {
        let now = Instant::now();
        let mut cache = KeyCache::default();
        assert_eq!(cache.local_caps(), LOCAL_WAVE2_CAPS);
        let s1 = session(1, 1);
        cache.observe_session(s1, now);

        // Hello always goes out first (0.5.97 compatible).
        let hello = cache.next_control(s1, now).expect("hello");
        assert!(matches!(hello, Control::Hello { key_ref_version: 1 }));
        cache.control_result(s1, &hello, true);
        cache.received_hello(s1);
        assert!(cache.supports_v3(s1));
        // Before Capabilities exchange, all Wave 2 caps are false (A15).
        assert!(!cache.supports_cap(s1, CAP_WIRE_PRUNE_GRAFT));
        assert!(!cache.supports_cap(s1, CAP_UNSIGNED_CONTROL_V1));

        // Local Capabilities advertisement emits once after Hello.
        let caps = cache.next_control(s1, now).expect("caps");
        assert!(matches!(
            caps,
            Control::Capabilities {
                flags,
                acked_peer_flags: None
            } if flags == LOCAL_WAVE2_CAPS
        ));
        let encoded = encode_control(caps.clone()).expect("encode caps");
        assert!(matches!(
            decode_control(&encoded).expect("decode caps"),
            Control::Capabilities {
                flags,
                acked_peer_flags: None
            } if flags == LOCAL_WAVE2_CAPS
        ));
        cache.control_result(s1, &caps, true);
        // Peer has not advertised yet -> still false.
        assert!(!cache.supports_cap(s1, CAP_WIRE_PRUNE_GRAFT));
        assert!(!cache.can_accept_cap(s1, CAP_WIRE_PRUNE_GRAFT));

        // Peer advertises a subset + an unknown future bit WITHOUT echoing our
        // flags yet -> we can ACCEPT peer's subset, MUST queue our confirmation
        // echo, and MUST NOT activate outbound `supports_cap` until confirmed!
        let subset = CAP_WIRE_PRUNE_GRAFT | CAP_IDONTWANT | (1 << 60);
        cache
            .received_capabilities(s1, subset, None)
            .expect("accept initial peer caps");
        assert!(cache.can_accept_cap(s1, CAP_WIRE_PRUNE_GRAFT));
        assert!(!cache.supports_cap(s1, CAP_WIRE_PRUNE_GRAFT));
        assert!(!cache.has_any_wave2_peer());

        // Confirmation echo queues with `acked_peer_flags == Some(subset)`.
        let ack = cache.next_control(s1, now).expect("caps confirmation ack");
        assert!(matches!(
            ack,
            Control::Capabilities {
                flags,
                acked_peer_flags: Some(acked)
            } if flags == LOCAL_WAVE2_CAPS && acked == subset
        ));
        cache.control_result(s1, &ack, true);
        assert!(cache.next_control(s1, now).is_none());

        // Mismatched confirmation echo is rejected and leaves outbound off.
        assert!(cache
            .received_capabilities(s1, subset, Some(CAP_WIRE_PRUNE_GRAFT))
            .is_err());
        assert!(!cache.supports_cap(s1, CAP_WIRE_PRUNE_GRAFT));

        // Exact confirmation echo activates outbound mutual intersection.
        cache
            .received_capabilities(s1, subset, Some(LOCAL_WAVE2_CAPS))
            .expect("accept confirmed peer caps");
        assert!(cache.has_any_wave2_peer());
        assert!(cache.supports_cap(s1, CAP_WIRE_PRUNE_GRAFT));
        assert!(cache.supports_cap(s1, CAP_IDONTWANT));
        assert!(!cache.supports_cap(s1, CAP_UNSIGNED_CONTROL_V1));
        assert!(!cache.supports_cap(s1, CAP_CONTENT_BOUND_MSG_ID));
        assert!(!cache.supports_cap(s1, 1 << 60));

        // Identical repeat is idempotent; conflicting re-advertisement fails.
        cache
            .received_capabilities(s1, subset, Some(LOCAL_WAVE2_CAPS))
            .expect("idempotent repeat");
        assert!(cache
            .received_capabilities(s1, LOCAL_WAVE2_CAPS, Some(LOCAL_WAVE2_CAPS))
            .is_err());

        // Dropped initial Capabilities self-heals via confirmation without
        // ever allowing one-way unsigned batch desync (Opus Major #9).
        let mut a = KeyCache::default();
        let mut b = KeyCache::default();
        let sa = session(10, 1);
        let sb = session(11, 1);
        a.observe_session(sa, now);
        b.observe_session(sb, now);
        for (c, s) in [(&mut a, sa), (&mut b, sb)] {
            let h = c.next_control(s, now).expect("hello");
            c.control_result(s, &h, true);
            c.received_hello(s);
        }
        // A's initial Capabilities is sent and LOST in transit.
        let a_init = a.next_control(sa, now).expect("a init caps");
        a.control_result(sa, &a_init, true);
        // B's initial Capabilities arrives at A.
        let b_init = b.next_control(sb, now).expect("b init caps");
        b.control_result(sb, &b_init, true);
        let Control::Capabilities {
            flags: bf,
            acked_peer_flags: ba,
        } = b_init
        else {
            panic!("expected caps");
        };
        a.received_capabilities(sa, bf, ba).expect("a receives b");
        // Critical safety check: A MUST NOT send unsigned batches yet because B
        // never received A's initial frame!
        assert!(!a.supports_cap(sa, CAP_UNSIGNED_CONTROL_V1));
        assert!(!b.supports_cap(sb, CAP_UNSIGNED_CONTROL_V1));
        // A replies with confirmation carrying BOTH A's flags and B's echo.
        let a_ack = a.next_control(sa, now).expect("a ack");
        a.control_result(sa, &a_ack, true);
        let Control::Capabilities {
            flags: af,
            acked_peer_flags: aa,
        } = a_ack
        else {
            panic!("expected ack");
        };
        b.received_capabilities(sb, af, aa)
            .expect("b receives a ack");
        // B is now confirmed AND A can already accept B's unsigned batches!
        assert!(b.supports_cap(sb, CAP_UNSIGNED_CONTROL_V1));
        assert!(a.can_accept_cap(sa, CAP_UNSIGNED_CONTROL_V1));
        // B sends its confirmation back -> both sides fully active!
        let b_ack = b.next_control(sb, now).expect("b ack");
        b.control_result(sb, &b_ack, true);
        let Control::Capabilities {
            flags: bf2,
            acked_peer_flags: ba2,
        } = b_ack
        else {
            panic!("expected b ack");
        };
        a.received_capabilities(sa, bf2, ba2)
            .expect("a receives b ack");
        assert!(a.supports_cap(sa, CAP_UNSIGNED_CONTROL_V1));
        assert!(b.supports_cap(sb, CAP_UNSIGNED_CONTROL_V1));
        // Exchange terminates cleanly with no further control frames.
        assert!(a.next_control(sa, now).is_none());
        assert!(b.next_control(sb, now).is_none());

        // Session reconnect (new generation) resets all negotiated caps.
        let s2 = session(1, 2);
        cache.observe_session(s2, now);
        assert!(!cache.supports_cap(s2, CAP_WIRE_PRUNE_GRAFT));
        assert!(!cache.supports_v3(s2));

        // Legacy mode (local_caps == 0) emits only Hello, never Capabilities.
        let mut legacy = KeyCache::default();
        legacy.set_local_caps(0);
        let ls = session(2, 1);
        legacy.observe_session(ls, now);
        let lhello = legacy.next_control(ls, now).expect("legacy hello");
        legacy.control_result(ls, &lhello, true);
        legacy.received_hello(ls);
        assert!(legacy.next_control(ls, now).is_none());
        assert!(legacy.supports_v3(ls));
        assert!(!legacy.supports_cap(ls, CAP_WIRE_PRUNE_GRAFT));
        assert!(!legacy.has_any_wave2_peer());
    }

    #[test]
    fn cap_key_domain_v1_reserves_bit_6_and_isolates_transport_and_agent_domains() {
        assert_eq!(CAP_KEY_DOMAIN_V1, 1 << 6);
        assert_eq!(CAP_UNSIGNED_KEY_CONTROL_V1, 1 << 7);
        assert_ne!(LOCAL_WAVE2_CAPS & CAP_KEY_DOMAIN_V1, 0);

        let pk = vec![0x5c; KEY_BYTES];
        let transport_ref = KeyRef::from_public_key(KeyDomain::TransportPeerV2, &pk);
        let agent_ref = KeyRef::from_public_key(KeyDomain::AgentSha256, &pk);
        assert_ne!(transport_ref.id, agent_ref.id);
        assert!(transport_ref.matches(&pk));
        assert!(agent_ref.matches(&pk));
        assert!(!KeyRef::new(KeyDomain::AgentSha256, transport_ref.id).matches(&pk));
        assert!(!KeyRef::new(KeyDomain::TransportPeerV2, agent_ref.id).matches(&pk));

        let mut cache = KeyCache::default();
        assert!(cache.note_verified_key_ref(transport_ref, pk.clone(), None));
        assert!(cache.lookup_arc_counted(transport_ref).is_some());
        assert!(cache.lookup_arc_counted(agent_ref).is_none());
        assert!(cache
            .lookup_arc_counted(KeyRef::agent_sha256(transport_ref.id))
            .is_none());

        assert!(!cache.note_verified_key_ref(
            KeyRef::agent_sha256(transport_ref.id),
            pk.clone(),
            None
        ));
        assert_eq!(cache.snapshot().hash_mismatches, 1);

        assert!(cache.note_verified_key_ref(agent_ref, pk.clone(), None));
        assert!(cache.lookup_arc_counted(agent_ref).is_some());
        assert!(cache
            .lookup_arc_counted(KeyRef::transport_peer_v2(PeerId::new(agent_ref.id)))
            .is_none());

        let req_wire = encode_control(Control::DomainRequest {
            keys: vec![agent_ref],
        })
        .expect("encode domain request");
        assert!(preflight_unsigned_key_control(&req_wire).is_ok());
        assert!(matches!(
            decode_control(&req_wire).expect("decode domain request"),
            Control::DomainRequest { keys } if keys == vec![agent_ref]
        ));

        let resp_wire = encode_control(Control::DomainResponse {
            entries: vec![(agent_ref, pk.clone())],
        })
        .expect("encode domain response");
        assert!(preflight_unsigned_key_control(&resp_wire).is_ok());
        assert!(decode_control(&resp_wire).is_ok());

        let cross_domain_forged = postcard::to_stdvec(&ControlPayload {
            magic: CONTROL_MAGIC,
            version: 1,
            body: Control::DomainResponse {
                entries: vec![(KeyRef::agent_sha256(transport_ref.id), pk)],
            },
        })
        .expect("forged payload");
        assert!(decode_control(&cross_domain_forged)
            .unwrap_err()
            .to_string()
            .contains("hash mismatch"));
    }

    fn test_now() -> Instant {
        crate::TopicState::new().last_activity
    }

    #[test]
    fn domain_controls_require_cap_key_domain_v1_confirmation() {
        let now = test_now();
        let pk = vec![0x3a; KEY_BYTES];
        let agent_ref = KeyRef::from_public_key(KeyDomain::AgentSha256, &pk);
        let mut cache = KeyCache::default();

        // Peer without CAP_KEY_DOMAIN_V1 refuses AgentSha256 miss parking.
        let s_old = session(20, 1);
        let caps_no_domain = LOCAL_WAVE2_CAPS & !CAP_KEY_DOMAIN_V1;
        cache.observe_session(s_old, now);
        let h = cache.next_control(s_old, now).expect("hello");
        cache.control_result(s_old, &h, true);
        cache.received_hello(s_old);
        let c = cache.next_control(s_old, now).expect("caps");
        cache.control_result(s_old, &c, true);
        cache
            .received_capabilities(s_old, caps_no_domain, Some(LOCAL_WAVE2_CAPS))
            .expect("old caps");
        let ack = cache.next_control(s_old, now).expect("caps ack");
        cache.control_result(s_old, &ack, true);
        assert!(!cache.supports_cap(s_old, CAP_KEY_DOMAIN_V1));
        assert!(!cache.queue_miss_ref(s_old, agent_ref, Bytes::from_static(b"sgss"), now));

        // Peer with CAP_KEY_DOMAIN_V1 received (1-RTT window before confirmation echo)
        // parks the frame and holds DomainRequest until Capabilities confirmation arrives.
        let s_new = session(21, 1);
        cache.observe_session(s_new, now);
        let h = cache.next_control(s_new, now).expect("hello");
        cache.control_result(s_new, &h, true);
        cache.received_hello(s_new);
        let c = cache.next_control(s_new, now).expect("caps");
        cache.control_result(s_new, &c, true);
        cache
            .received_capabilities(s_new, LOCAL_WAVE2_CAPS, None)
            .expect("peer caps unacked");
        assert!(cache.can_accept_cap(s_new, CAP_KEY_DOMAIN_V1));
        assert!(!cache.supports_cap(s_new, CAP_KEY_DOMAIN_V1));
        assert!(cache.queue_miss_ref(s_new, agent_ref, Bytes::from_static(b"sgss"), now));
        // Confirmation ack flushes first without blocked DomainRequest consuming tokens.
        let caps_ack = cache.next_control(s_new, now).expect("caps ack first");
        assert!(matches!(
            caps_ack,
            Control::Capabilities {
                acked_peer_flags: Some(_),
                ..
            }
        ));
        cache.control_result(s_new, &caps_ack, true);
        assert!(cache.next_control(s_new, now).is_none());

        // Once peer echoes our caps, DomainRequest flushes immediately.
        cache
            .received_capabilities(s_new, LOCAL_WAVE2_CAPS, Some(LOCAL_WAVE2_CAPS))
            .expect("peer confirms caps");
        assert!(matches!(
            cache.next_control(s_new, now),
            Some(Control::DomainRequest { keys }) if keys == vec![agent_ref]
        ));
    }
}
