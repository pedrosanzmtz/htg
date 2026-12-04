//! A contention-free counter for hot paths.

use std::sync::atomic::{AtomicU64, Ordering};

/// Number of shards in [`ShardedCounter`].
const COUNTER_SHARDS: usize = 16;

/// A counter split over cache lines, so threads don't contend on one atomic.
pub(crate) struct ShardedCounter {
    shards: [PaddedCounter; COUNTER_SHARDS],
}

#[repr(align(128))]
#[derive(Default)]
struct PaddedCounter(AtomicU64);

impl ShardedCounter {
    pub(crate) fn new() -> Self {
        Self {
            shards: Default::default(),
        }
    }

    /// Add one and return this shard's previous value.
    #[inline]
    pub(crate) fn increment(&self) -> u64 {
        self.shards[counter_shard()]
            .0
            .fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn sum(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.0.load(Ordering::Relaxed))
            .sum()
    }
}

/// This thread's counter shard, assigned round-robin on first use.
#[inline]
fn counter_shard() -> usize {
    use std::sync::atomic::AtomicUsize;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: usize = NEXT.fetch_add(1, Ordering::Relaxed) % COUNTER_SHARDS;
    }
    SHARD.with(|s| *s)
}
