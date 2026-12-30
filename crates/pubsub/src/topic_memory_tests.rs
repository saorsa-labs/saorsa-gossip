//! XX-312 M1: per-topic heap cost under a counting global allocator.
//!
//! The counter is thread-local, so tests running in parallel in this binary
//! do not disturb a measurement taken on one thread.

use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;

thread_local! {
    // `const` init and no destructor: safe to touch from inside the allocator.
    static LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
}

fn record(delta: isize) {
    let _ = LIVE_BYTES.try_with(|live| live.set(live.get().wrapping_add(delta)));
}

// SAFETY: every call is forwarded unchanged to `System`; the bookkeeping
// neither allocates nor unwinds.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            record(layout.size() as isize);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc_zeroed(layout);
        if !ptr.is_null() {
            record(layout.size() as isize);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        record(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = System.realloc(ptr, layout, new_size);
        if !new_ptr.is_null() {
            record(new_size as isize - layout.size() as isize);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Net heap bytes still held by the value `build` returns.
fn live_bytes_of<T>(build: impl FnOnce() -> T) -> (T, usize) {
    let before = LIVE_BYTES.with(Cell::get);
    let value = build();
    let held = LIVE_BYTES.with(Cell::get).wrapping_sub(before);
    assert!(held >= 0, "negative live-byte count: {held}");
    (value, held.unsigned_abs())
}

fn id(index: usize) -> [u8; 32] {
    *blake3::hash(&index.to_le_bytes()).as_bytes()
}

fn one_message_topic(index: usize) -> TopicState {
    let payload = Bytes::from(index.to_le_bytes().to_vec());
    let msg_id = id(index);
    let header = MessageHeader {
        version: 1,
        payload_hash: None,
        created_at_secs: None,
        topic: TopicId::new(msg_id),
        msg_id,
        kind: MessageKind::Eager,
        hop: 0,
        ttl: 10,
    };

    let mut state = TopicState::new();
    assert!(state.cache_message_with_auth(msg_id, payload.clone(), header, true, None));
    assert!(!state.is_payload_replay(&payload));
    state
}

/// A one-message topic that has also touched every other per-topic LRU table.
fn all_tables_topic(index: usize) -> TopicState {
    let mut state = one_message_topic(index);
    let now = state.last_activity;
    let msg_id = id(index);
    let peer = PeerId::new(msg_id);

    state.record_replay_dropped_id(msg_id, false);
    state.record_v3_seen_id(msg_id, false, now);
    state.exclude_peer_from_ihave(msg_id, peer, now);
    state.record_graft_sent(msg_id, peer, now);
    assert!(state.claim_idontwant_emit(msg_id, now));
    state.record_peer_dont_want(peer, msg_id, now);
    assert!(state.allow_duplicate_from_peer(peer, now));

    // Every table must hold an entry, or the measurement misses it.
    assert_eq!(state.message_cache.lru.len(), 1);
    assert_eq!(state.replay_cache.len(), 1);
    assert_eq!(state.replay_dropped_ids.len(), 1);
    assert_eq!(len_and_cap(&state.v3_seen_ids).0, 1);
    assert_eq!(len_and_cap(&state.ihave_excluded_peers).0, 1);
    assert_eq!(len_and_cap(&state.recent_graft_sent).0, 1);
    assert_eq!(len_and_cap(&state.sent_idontwant).0, 1);
    assert_eq!(len_and_cap(&state.peer_dont_want).0, 1);
    assert_eq!(len_and_cap(&state.signer_dup_buckets).0, 1);
    state
}

/// `(len, cap)` of a lazy table; `(0, 0)` while it is unallocated.
fn len_and_cap<K: std::hash::Hash + Eq, V>(table: &Option<LruCache<K, V>>) -> (usize, usize) {
    table
        .as_ref()
        .map_or((0, 0), |lru| (lru.len(), lru.cap().get()))
}

fn assert_topics_stay_small(label: &str, build: fn(usize) -> TopicState) {
    const TOPICS: usize = 1_000;
    // XX-312 requires under 64 KB and targets under 8 KB; hold the target.
    const MAX_BYTES_PER_TOPIC: usize = 8 * 1024;

    // The counter must see a known allocation, or the bound proves nothing.
    let (_probe, probe_bytes) = live_bytes_of(|| Vec::<u8>::with_capacity(4_096));
    assert_eq!(probe_bytes, 4_096);

    // The Vec's own buffer is counted, so the inline struct size is included.
    let (topics, held) = live_bytes_of(|| (0..TOPICS).map(build).collect::<Vec<TopicState>>());
    let per_topic = held / topics.len();
    println!("XX-312 M1: {per_topic} heap bytes per TopicState ({label})");

    assert!(
        per_topic < MAX_BYTES_PER_TOPIC,
        "{per_topic} heap bytes per TopicState ({label}), limit {MAX_BYTES_PER_TOPIC}"
    );
}

#[test]
fn one_message_topic_state_stays_small() {
    assert_topics_stay_small("one message", one_message_topic);
}

#[test]
fn topic_state_using_every_lru_table_stays_small() {
    assert_topics_stay_small("all LRU tables", all_tables_topic);
}

#[test]
fn sparse_replay_tables_keep_their_caps_and_lru_eviction() {
    const CAP: usize = REPLAY_CACHE_MAX_ENTRIES;
    let mut state = TopicState::new();
    assert_eq!(state.message_cache.lru.cap().get(), MAX_CACHE_SIZE);
    assert_eq!(state.replay_cache.cap().get(), CAP);
    assert_eq!(state.replay_dropped_ids.cap().get(), CAP);

    for index in 0..CAP {
        assert!(!state.is_payload_replay(&index.to_le_bytes()));
        state.record_replay_dropped_id(id(index), false);
    }
    // Refresh the oldest entry, then overflow by one: entry 1 must go instead.
    assert!(state.is_payload_replay(&0_usize.to_le_bytes()));
    state.record_replay_dropped_id(id(0), false);
    assert!(!state.is_payload_replay(&CAP.to_le_bytes()));
    state.record_replay_dropped_id(id(CAP), false);

    assert_eq!(state.replay_cache.len(), CAP);
    assert_eq!(state.replay_dropped_ids.len(), CAP);
    for (index, kept) in [(0, true), (1, false), (2, true), (CAP, true)] {
        assert_eq!(state.replay_cache.contains(&id(index)), kept);
        assert_eq!(state.replay_dropped_ids.contains(&id(index)), kept);
    }
}

#[test]
fn sparse_lazy_tables_keep_their_caps() {
    let mut state = TopicState::new();
    let now = state.last_activity;
    let peer = PeerId::new(id(0));

    for index in 0..=V3_SEEN_CACHE_CAPACITY {
        state.record_v3_seen_id(id(index), false, now);
    }
    for index in 0..=MAX_PENDING_IHAVE {
        state.exclude_peer_from_ihave(id(index), peer, now);
        state.record_graft_sent(id(index), peer, now);
    }
    for index in 0..=MAX_IDONTWANT_ENTRIES_PER_TOPIC {
        assert!(state.claim_idontwant_emit(id(index), now));
        state.record_peer_dont_want(peer, id(index), now);
    }
    for index in 0..=SIGNER_DUP_BUCKET_CAPACITY {
        assert!(state.allow_duplicate_from_peer(PeerId::new(id(index)), now));
    }

    // One past the cap: each table is full, not larger.
    let full = |cap: usize| (cap, cap);
    assert_eq!(
        len_and_cap(&state.v3_seen_ids),
        full(V3_SEEN_CACHE_CAPACITY)
    );
    assert_eq!(
        len_and_cap(&state.ihave_excluded_peers),
        full(MAX_PENDING_IHAVE)
    );
    assert_eq!(
        len_and_cap(&state.recent_graft_sent),
        full(MAX_IHAVE_BATCH_SIZE)
    );
    assert_eq!(
        len_and_cap(&state.sent_idontwant),
        full(MAX_IDONTWANT_ENTRIES_PER_TOPIC)
    );
    assert_eq!(
        len_and_cap(&state.peer_dont_want),
        full(MAX_IDONTWANT_ENTRIES_PER_TOPIC)
    );
    assert_eq!(
        len_and_cap(&state.signer_dup_buckets),
        full(SIGNER_DUP_BUCKET_CAPACITY)
    );
}
