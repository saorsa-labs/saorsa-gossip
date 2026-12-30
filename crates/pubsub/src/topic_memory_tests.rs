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

fn one_message_topic(index: usize) -> TopicState {
    let payload = Bytes::from(index.to_le_bytes().to_vec());
    let msg_id: MessageIdType = *blake3::hash(&payload).as_bytes();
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

#[test]
fn one_message_topic_state_stays_small() {
    const TOPICS: usize = 1_000;
    // XX-312 requires under 64 KB and targets under 8 KB; hold the target.
    const MAX_BYTES_PER_TOPIC: usize = 8 * 1024;

    // The counter must see a known allocation, or the bound proves nothing.
    let (_probe, probe_bytes) = live_bytes_of(|| Vec::<u8>::with_capacity(4_096));
    assert_eq!(probe_bytes, 4_096);

    // The Vec's own buffer is counted, so the inline struct size is included.
    let (topics, held) = live_bytes_of(|| {
        (0..TOPICS)
            .map(one_message_topic)
            .collect::<Vec<TopicState>>()
    });
    let per_topic = held / topics.len();
    println!("XX-312 M1: {per_topic} heap bytes per one-message TopicState");

    assert!(per_topic > 0);
    assert!(
        per_topic < MAX_BYTES_PER_TOPIC,
        "{per_topic} heap bytes per one-message TopicState, limit {MAX_BYTES_PER_TOPIC}"
    );
}

#[test]
fn sparse_topic_tables_keep_their_caps_and_lru_eviction() {
    let mut state = TopicState::new();
    assert_eq!(state.message_cache.lru.cap().get(), MAX_CACHE_SIZE);
    assert_eq!(state.replay_cache.cap().get(), REPLAY_CACHE_MAX_ENTRIES);
    assert_eq!(
        state.replay_dropped_ids.cap().get(),
        REPLAY_CACHE_MAX_ENTRIES
    );

    let id = |index: usize| *blake3::hash(&index.to_le_bytes()).as_bytes();
    for index in 0..=REPLAY_CACHE_MAX_ENTRIES {
        assert!(!state.is_payload_replay(&index.to_le_bytes()));
        state.record_replay_dropped_id(id(index), false);
    }

    // One past the cap evicts exactly the oldest entry. `message_cache` has its
    // own count, byte and age eviction tests.
    assert_eq!(state.replay_cache.len(), REPLAY_CACHE_MAX_ENTRIES);
    assert_eq!(state.replay_dropped_ids.len(), REPLAY_CACHE_MAX_ENTRIES);
    assert!(!state.replay_cache.contains(&id(0)));
    assert!(!state.replay_dropped_ids.contains(&id(0)));
    assert!(state.replay_cache.contains(&id(1)));
    assert!(state.replay_dropped_ids.contains(&id(1)));
}
