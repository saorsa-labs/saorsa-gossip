use crate::key_cache::KeyRef;
use anyhow::{anyhow, ensure, Result};
use bytes::Bytes;
use saorsa_gossip_types::{MessageHeader, MessageKind, TopicId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

pub(crate) const SINGLE_SIG_MARKER: &[u8; 6] = b"\xffSGSS\x01";
pub(crate) const MAX_SINGLE_SIG_PAYLOAD_BYTES: usize = 1024 * 1024 + 6000;
const TOPIC_BYTES: usize = 32;
const MAX_LEN_VARINT_BYTES: usize = 3;
const SYNTHETIC_TTL: u8 = 10;

/// Maximum past age (`300 s`) accepted for an SGSS inner origin timestamp.
pub const SINGLE_SIG_MAX_PAST_AGE_SECS: u64 = 300;
/// Maximum future clock skew (`60 s`) accepted for an SGSS inner origin timestamp.
pub const SINGLE_SIG_MAX_FUTURE_SKEW_SECS: u64 = 60;

/// Return `true` iff `origin_ts_secs` lies within `[-300 s, +60 s]` of `now_secs`.
///
/// An [`InnerSignatureValidator`] MUST validate framing, topic binding, and
/// [`is_timestamp_fresh`] before returning [`InnerVerdict::UnknownKey`].
pub const fn is_timestamp_fresh(origin_ts_secs: u64, now_secs: u64) -> bool {
    now_secs.saturating_sub(origin_ts_secs) <= SINGLE_SIG_MAX_PAST_AGE_SECS
        && origin_ts_secs.saturating_sub(now_secs) <= SINGLE_SIG_MAX_FUTURE_SKEW_SECS
}

/// Verdict returned by an [`InnerSignatureValidator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InnerVerdict {
    /// The inner signature is valid, binds the topic and the full payload,
    /// and is fresh. `origin` identifies the inner signer.
    Valid {
        /// Identity of the inner signer (e.g. the agent key id).
        origin: [u8; 32],
    },
    /// Framing, topic binding, and `[-300 s, +60 s]` freshness passed, but the
    /// referenced signing key is not yet in the local key cache.
    UnknownKey(KeyRef),
    /// The payload must be dropped.
    Invalid,
}

/// Application-supplied authenticator for SGSS frames on one topic.
///
/// Registering a validator makes the topic eligible for unsigned outer
/// frames, so the validator becomes the sole authentication boundary for
/// those frames.
pub trait InnerSignatureValidator: Send + Sync {
    /// Pure, synchronous and bounded. MUST check framing, that the payload
    /// binds `topic`, and `[-300 s, +60 s]` origin freshness
    /// ([`is_timestamp_fresh`]) BEFORE looking up the key or returning
    /// [`InnerVerdict::UnknownKey`], and then verify the inner signature over
    /// the full `payload`. No I/O or side effects.
    fn verify(&self, topic: &TopicId, payload: &[u8]) -> InnerVerdict;
}

/// Process-local single-signature frame counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SingleSigStatsSnapshot {
    /// SGSS frames handed to the transport.
    pub frames_sent: u64,
    /// SGSS frames whose inner signature verified.
    pub frames_accepted: u64,
    /// SGSS frames parked awaiting a cold inner key via `KeyCache`.
    pub frames_parked: u64,
    /// SGSS frames refused before verification (malformed, sessionless,
    /// non-negotiated session, or topic without a validator).
    pub frames_refused: u64,
    /// SGSS frames whose inner signature failed verification.
    pub frames_invalid: u64,
    /// Cached SGSS-only entries upgraded in place by a verified outer-signed
    /// v3 duplicate while a non-SGSS peer needed a signed copy.
    pub frames_upgraded: u64,
    /// Sends, IHAVE advertisements or IWANT replies skipped because the only
    /// cached copy is unsigned and the peer cannot receive SGSS.
    pub unservable: u64,
}

#[derive(Default)]
struct Counters {
    frames_sent: AtomicU64,
    frames_accepted: AtomicU64,
    frames_parked: AtomicU64,
    frames_refused: AtomicU64,
    frames_invalid: AtomicU64,
    frames_upgraded: AtomicU64,
    unservable: AtomicU64,
}

#[derive(Default)]
pub(crate) struct SingleSigState {
    validators: RwLock<HashMap<TopicId, Arc<dyn InnerSignatureValidator>>>,
    enabled: AtomicBool,
    egress_killed: AtomicBool,
    counters: Counters,
}

impl SingleSigState {
    pub(crate) fn register(&self, topic: TopicId, validator: Arc<dyn InnerSignatureValidator>) {
        let mut guard = match self.validators.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.insert(topic, validator);
    }

    pub(crate) fn unregister(&self, topic: &TopicId) {
        let mut guard = match self.validators.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(topic);
    }

    pub(crate) fn validator(&self, topic: &TopicId) -> Option<Arc<dyn InnerSignatureValidator>> {
        let guard = match self.validators.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(topic).cloned()
    }

    pub(crate) fn is_eligible(&self, topic: &TopicId) -> bool {
        let guard = match self.validators.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.contains_key(topic)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_egress_killed(&self, killed: bool) {
        self.egress_killed.store(killed, Ordering::Release);
    }

    pub(crate) fn egress_killed(&self) -> bool {
        self.egress_killed.load(Ordering::Acquire)
    }

    pub(crate) fn may_emit(&self, topic: &TopicId) -> bool {
        !self.egress_killed() && self.is_eligible(topic)
    }

    pub(crate) fn record_sent(&self) {
        self.counters.frames_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_accepted(&self) {
        self.counters
            .frames_accepted
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_parked(&self) {
        self.counters.frames_parked.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_refused(&self) {
        self.counters.frames_refused.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_invalid(&self) {
        self.counters.frames_invalid.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_upgraded(&self) {
        self.counters
            .frames_upgraded
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_unservable(&self) {
        self.counters.unservable.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> SingleSigStatsSnapshot {
        SingleSigStatsSnapshot {
            frames_sent: self.counters.frames_sent.load(Ordering::Relaxed),
            frames_accepted: self.counters.frames_accepted.load(Ordering::Relaxed),
            frames_parked: self.counters.frames_parked.load(Ordering::Relaxed),
            frames_refused: self.counters.frames_refused.load(Ordering::Relaxed),
            frames_invalid: self.counters.frames_invalid.load(Ordering::Relaxed),
            frames_upgraded: self.counters.frames_upgraded.load(Ordering::Relaxed),
            unservable: self.counters.unservable.load(Ordering::Relaxed),
        }
    }
}

pub(crate) fn is_single_sig(bytes: &[u8]) -> bool {
    bytes.starts_with(SINGLE_SIG_MARKER)
}

fn put_varint(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn take_len_varint(bytes: &[u8]) -> Result<(usize, &[u8])> {
    let mut value: usize = 0;
    for (index, &byte) in bytes.iter().enumerate().take(MAX_LEN_VARINT_BYTES) {
        value |= usize::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            ensure!(index == 0 || byte != 0, "non-canonical SGSS length varint");
            return Ok((value, &bytes[index + 1..]));
        }
    }
    Err(anyhow!("truncated or oversized SGSS length varint"))
}

fn take_varint_u64(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value: u64 = 0;
    for (index, &byte) in bytes.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f).checked_shl(7 * index as u32)?;
        if byte & 0x80 == 0 {
            return Some((value, &bytes[index + 1..]));
        }
    }
    None
}

pub(crate) fn encode(topic: &TopicId, payload: &[u8]) -> Result<Bytes> {
    ensure!(
        payload.len() <= MAX_SINGLE_SIG_PAYLOAD_BYTES,
        "SGSS payload exceeds byte limit"
    );
    let mut out = Vec::with_capacity(
        SINGLE_SIG_MARKER.len() + TOPIC_BYTES + MAX_LEN_VARINT_BYTES + payload.len(),
    );
    out.extend_from_slice(SINGLE_SIG_MARKER);
    out.extend_from_slice(&topic.to_bytes());
    put_varint(&mut out, payload.len());
    out.extend_from_slice(payload);
    Ok(out.into())
}

pub(crate) fn decode(bytes: &[u8]) -> Result<(TopicId, &[u8])> {
    let body = bytes
        .strip_prefix(SINGLE_SIG_MARKER)
        .ok_or_else(|| anyhow!("missing SGSS marker"))?;
    ensure!(body.len() >= TOPIC_BYTES, "truncated SGSS topic");
    let (topic_bytes, rest) = body.split_at(TOPIC_BYTES);
    let mut topic = [0u8; TOPIC_BYTES];
    topic.copy_from_slice(topic_bytes);
    let topic = TopicId::new(topic);
    ensure!(
        topic != crate::key_cache::control_topic(),
        "SGSS frame on reserved control topic"
    );
    let (len, rest) = take_len_varint(rest)?;
    ensure!(
        len <= MAX_SINGLE_SIG_PAYLOAD_BYTES,
        "SGSS payload exceeds byte limit"
    );
    ensure!(rest.len() >= len, "truncated SGSS payload");
    ensure!(rest.len() == len, "trailing SGSS frame bytes");
    Ok((topic, rest))
}

pub(crate) fn synthetic_header(topic: TopicId, payload: &[u8], now_secs: u64) -> MessageHeader {
    let payload_hash = *blake3::hash(payload).as_bytes();
    MessageHeader {
        version: 3,
        topic,
        msg_id: MessageHeader::calculate_content_bound_msg_id(&topic, &payload_hash),
        kind: MessageKind::Eager,
        hop: 0,
        ttl: SYNTHETIC_TTL,
        payload_hash: Some(payload_hash),
        created_at_secs: Some(now_secs),
    }
}

pub(crate) struct RawEager<'a> {
    pub(crate) header: MessageHeader,
    pub(crate) payload: &'a [u8],
    pub(crate) signature_len: u64,
}

pub(crate) fn split_raw_eager(bytes: &[u8]) -> Option<RawEager<'_>> {
    let (header, rest) = postcard::take_from_bytes::<MessageHeader>(bytes).ok()?;
    if header.kind != MessageKind::Eager {
        return None;
    }
    let (&tag, rest) = rest.split_first()?;
    if tag != 1 {
        return None;
    }
    let (len, rest) = take_varint_u64(rest)?;
    let len = usize::try_from(len).ok()?;
    if rest.len() < len {
        return None;
    }
    let (payload, rest) = rest.split_at(len);
    let (signature_len, _) = take_varint_u64(rest)?;
    Some(RawEager {
        header,
        payload,
        signature_len,
    })
}

pub(crate) fn is_unsigned_raw_eager(bytes: &[u8]) -> bool {
    bytes.first() == Some(&3) && split_raw_eager(bytes).is_some_and(|raw| raw.signature_len == 0)
}

pub(crate) fn from_raw_eager(bytes: &[u8]) -> Option<(TopicId, [u8; 32], Bytes)> {
    let raw = split_raw_eager(bytes)?;
    if raw.header.version != 3 {
        return None;
    }
    let payload_hash = *blake3::hash(raw.payload).as_bytes();
    if raw.header.payload_hash != Some(payload_hash)
        || raw.header.msg_id
            != MessageHeader::calculate_content_bound_msg_id(&raw.header.topic, &payload_hash)
    {
        return None;
    }
    let frame = encode(&raw.header.topic, raw.payload).ok()?;
    Some((raw.header.topic, raw.header.msg_id, frame))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn marker_is_disjoint_from_other_wire_markers() {
        assert_ne!(&SINGLE_SIG_MARKER[..], &crate::key_cache::WIRE_MARKER[..]);
        assert_ne!(
            &SINGLE_SIG_MARKER[..],
            &crate::key_cache::PRIORITY_HINT_MARKER[..]
        );
        assert_ne!(
            &SINGLE_SIG_MARKER[..],
            &crate::control_batch::CONTROL_BATCH_MARKER[..]
        );
        assert_eq!(SINGLE_SIG_MARKER[0], 0xff);
    }

    #[test]
    fn frame_overhead_is_marker_topic_and_varint() {
        let topic = TopicId::new([7; 32]);
        for (len, varint) in [
            (0usize, 1usize),
            (127, 1),
            (128, 2),
            (16_383, 2),
            (16_384, 3),
        ] {
            let payload = vec![0xab; len];
            let frame = encode(&topic, &payload).expect("encode");
            assert_eq!(frame.len() - len, 6 + 32 + varint, "len {len}");
        }
        let max = vec![0u8; MAX_SINGLE_SIG_PAYLOAD_BYTES];
        let frame = encode(&topic, &max).expect("max encode");
        assert_eq!(frame.len() - max.len(), 6 + 32 + 3);
        assert!(encode(&topic, &vec![0u8; MAX_SINGLE_SIG_PAYLOAD_BYTES + 1]).is_err());
    }

    #[test]
    fn decode_rejects_truncated_trailing_oversized_and_non_canonical() {
        let topic = TopicId::new([1; 32]);
        let frame = encode(&topic, b"hello").expect("encode");
        assert_eq!(decode(&frame).expect("decode"), (topic, &b"hello"[..]));
        for cut in 0..frame.len() {
            assert!(decode(&frame[..cut]).is_err(), "truncated at {cut}");
        }
        let mut trailing = frame.to_vec();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
        let mut oversized = SINGLE_SIG_MARKER.to_vec();
        oversized.extend_from_slice(&[0; 32]);
        put_varint(&mut oversized, MAX_SINGLE_SIG_PAYLOAD_BYTES + 1);
        oversized.resize(oversized.len() + MAX_SINGLE_SIG_PAYLOAD_BYTES + 1, 0);
        assert!(decode(&oversized).is_err());
        let mut four_byte = SINGLE_SIG_MARKER.to_vec();
        four_byte.extend_from_slice(&[0; 32]);
        four_byte.extend_from_slice(&[0x80, 0x80, 0x80, 0x01]);
        assert!(decode(&four_byte).is_err());
        let mut non_canonical = SINGLE_SIG_MARKER.to_vec();
        non_canonical.extend_from_slice(&[0; 32]);
        non_canonical.extend_from_slice(&[0x85, 0x00]);
        non_canonical.extend_from_slice(&[0; 5]);
        assert!(decode(&non_canonical).is_err());
    }

    #[test]
    fn crypto_bytes_with_x0xv4e_sized_fixture_stay_within_budget() {
        const INNER_SIGNATURE: usize = 3_309;
        const KEY_REF: usize = 32;
        const ORIGIN_TS: usize = 8;
        let body = vec![0x5a; 512];
        let mut x0xv4e = Vec::new();
        x0xv4e.extend_from_slice(b"X0XV4E");
        x0xv4e.extend_from_slice(&[0x11; KEY_REF]);
        x0xv4e.extend_from_slice(&[0x22; ORIGIN_TS]);
        x0xv4e.extend_from_slice(&body);
        x0xv4e.extend_from_slice(&[0x33; INNER_SIGNATURE]);
        let topic = TopicId::new([9; 32]);
        let frame = encode(&topic, &x0xv4e).expect("encode");
        let outer_crypto = 0usize;
        let crypto = INNER_SIGNATURE + KEY_REF + outer_crypto;
        assert!(crypto <= 3_600, "crypto bytes {crypto}");
        let overhead = frame.len() - x0xv4e.len();
        assert_eq!(overhead, 6 + 32 + 2);
    }

    proptest! {
        #[test]
        fn encode_decode_round_trip(topic in any::<[u8; 32]>(), payload in proptest::collection::vec(any::<u8>(), 0..4096)) {
            let topic = TopicId::new(topic);
            let frame = encode(&topic, &payload).expect("encode");
            let (decoded_topic, decoded_payload) = decode(&frame).expect("decode");
            prop_assert_eq!(decoded_topic, topic);
            prop_assert_eq!(decoded_payload, &payload[..]);
            prop_assert_eq!(crate::peek_message_kind(&frame), Some(MessageKind::Eager));
            let inspected = crate::inspect_message_header(&frame).expect("inspect");
            prop_assert_eq!(inspected.topic, topic);
            prop_assert!(!inspected.hop_local_control);
        }

        #[test]
        fn arbitrary_bytes_never_panic(tail in proptest::collection::vec(any::<u8>(), 0..256)) {
            let mut framed = SINGLE_SIG_MARKER.to_vec();
            framed.extend_from_slice(&tail);
            for input in [&tail[..], &framed[..]] {
                let decoded = decode(input);
                let _ = crate::inspect_message_header(input);
                let _ = crate::peek_message_kind(input);
                let _ = is_unsigned_raw_eager(input);
                let _ = from_raw_eager(input);
                if let Ok((_, payload)) = decoded {
                    prop_assert_eq!(input.len(), 6 + 32 + payload.len() + if payload.len() < 128 { 1 } else { 2 });
                }
            }
        }

        #[test]
        fn truncated_or_extended_frames_are_rejected(payload in proptest::collection::vec(any::<u8>(), 0..512), cut in any::<prop::sample::Index>(), extra in proptest::collection::vec(any::<u8>(), 1..16)) {
            let frame = encode(&TopicId::new([3; 32]), &payload).expect("encode");
            let cut = cut.index(frame.len());
            prop_assert!(decode(&frame[..cut]).is_err());
            prop_assert!(crate::inspect_message_header(&frame[..cut]).is_none());
            let mut extended = frame.to_vec();
            extended.extend_from_slice(&extra);
            prop_assert!(decode(&extended).is_err());
            prop_assert!(crate::inspect_message_header(&extended).is_none());
            prop_assert!(crate::peek_message_kind(&extended).is_none());
        }
    }
}
