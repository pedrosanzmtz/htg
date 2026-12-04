//! Decoded-chunk slots and the buffer pool behind them.
//!
//! A [`Slot`] holds a generation (odd while a chunk is published), a pointer
//! to the chunk's buffer and a CLOCK reference bit, in 16 bytes. Readers take
//! no reference: they read the generation, then the samples, then the
//! generation again, and keep the samples only if it did not change (a
//! seqlock). Buffers come from a [`Pool`] and are recycled on eviction, never
//! freed while the pool lives, so a reader racing with an eviction reads
//! valid memory and throws the result away.
//!
//! Samples are read and written as [`AtomicI16`] with `Relaxed` ordering
//! (plain loads and stores on x86-64 and AArch64), so a racing read is not a
//! data race. A writer reusing a buffer issues a release fence before its
//! stores; a reader issues an acquire fence before re-checking the
//! generation. If a reader saw any value written into a recycled buffer, the
//! fences make it see the retirement that freed that buffer, and it retries.
//!
//! Publishing and retiring happen under the cache lock, which also orders a
//! retirement before the reuse of its buffer.

use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::ptr::NonNull;
use std::sync::atomic::{fence, AtomicI16, AtomicPtr, AtomicU32, AtomicU8, Ordering};

/// A chunk buffer owned by the pool: `len` samples.
pub(crate) type Buf = NonNull<AtomicI16>;

/// One chunk's slot.
pub(crate) struct Slot {
    /// Odd while a chunk is published. Changed only under the cache lock.
    gen: AtomicU32,
    /// CLOCK reference bit.
    refbit: AtomicU8,
    /// The published buffer. After the first publish it always points into a
    /// live pool buffer of this slot's length.
    buf: AtomicPtr<AtomicI16>,
}

impl Slot {
    #[cfg(test)]
    fn new() -> Self {
        Self {
            gen: AtomicU32::new(0),
            refbit: AtomicU8::new(0),
            buf: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// `n` empty slots, from zeroed memory (cheap even for many chunks).
    pub(crate) fn new_slice(n: usize) -> Box<[Slot]> {
        let b = Box::<[Slot]>::new_zeroed_slice(n);
        // SAFETY: all-zero bytes are a valid empty slot: generation 0,
        // reference bit 0, null buffer pointer.
        unsafe { b.assume_init() }
    }

    /// True if a chunk is published.
    #[inline]
    pub(crate) fn is_present(&self) -> bool {
        self.gen.load(Ordering::Acquire) & 1 == 1
    }

    /// The samples at `offs`, or `None` if no chunk is published. Marks the
    /// chunk as recently used.
    ///
    /// # Safety
    /// Every offset is less than the length of the buffers this slot
    /// publishes, and the pool those buffers come from outlives the call.
    #[inline(always)]
    pub(crate) unsafe fn read<const K: usize>(&self, offs: [usize; K]) -> Option<[i16; K]> {
        loop {
            let g = self.gen.load(Ordering::Acquire);
            if g & 1 == 0 {
                return None;
            }
            let p = self.buf.load(Ordering::Relaxed);
            // SAFETY: g is odd, so a publish stored `p` before it; `p` points
            // into a live pool buffer and each offset is inside it.
            let v = offs.map(|o| unsafe { (*p.add(o)).load(Ordering::Relaxed) });
            fence(Ordering::Acquire);
            if self.gen.load(Ordering::Relaxed) == g {
                if self.refbit.load(Ordering::Relaxed) == 0 {
                    self.refbit.store(1, Ordering::Relaxed);
                }
                return Some(v);
            }
            // The chunk was evicted (and maybe refilled) meanwhile: retry.
        }
    }

    /// Publish `buf`, which holds this slot's chunk. The caller holds the
    /// cache lock and the slot is empty.
    pub(crate) fn publish(&self, buf: Buf) {
        debug_assert!(!self.is_present());
        self.buf.store(buf.as_ptr(), Ordering::Relaxed);
        self.refbit.store(1, Ordering::Relaxed);
        self.gen.fetch_add(1, Ordering::Release);
    }

    /// Unpublish the chunk and return its buffer, or `None` if the slot is
    /// empty. The caller holds the cache lock.
    pub(crate) fn retire(&self) -> Option<Buf> {
        let g = self.gen.load(Ordering::Relaxed);
        if g & 1 == 0 {
            return None;
        }
        self.gen.store(g.wrapping_add(1), Ordering::Release);
        NonNull::new(self.buf.load(Ordering::Relaxed))
    }

    /// Clear the reference bit, returning whether it was set.
    pub(crate) fn take_refbit(&self) -> bool {
        self.refbit.swap(0, Ordering::Relaxed) != 0
    }
}

/// Chunk buffers: handed out, taken back and recycled; freed only when the
/// pool is dropped. Lives inside the cache lock.
#[derive(Default)]
pub(crate) struct Pool {
    /// Free buffers by length (packs with different chunk sizes can share a
    /// cache, so there are at most a few lengths).
    free: Vec<(usize, Vec<Buf>)>,
    /// Every buffer allocated, with its length.
    all: Vec<(Buf, usize)>,
    /// Buffers in `free`.
    nfree: usize,
}

// SAFETY: the pool owns its buffers; the pointers are only handed out under
// the cache lock and the buffers are accessed atomically.
unsafe impl Send for Pool {}

impl Pool {
    fn layout(len: usize) -> Layout {
        Layout::from_size_align(len.max(1) * 2, 64).expect("chunk buffer layout")
    }

    /// A free buffer of `len` samples, if there is one. Its contents are
    /// unspecified.
    pub(crate) fn pop(&mut self, len: usize) -> Option<Buf> {
        let b = self.free.iter_mut().find(|(l, _)| *l == len)?.1.pop()?;
        self.nfree -= 1;
        Some(b)
    }

    /// A new zeroed buffer of `len` samples, owned by the caller until it is
    /// handed to [`Pool::adopt`]. Needs no lock.
    pub(crate) fn alloc(len: usize) -> Buf {
        let layout = Self::layout(len);
        // SAFETY: the layout has non-zero size. Zeroed bytes are valid
        // `AtomicI16`s.
        let p = unsafe { alloc_zeroed(layout) } as *mut AtomicI16;
        let Some(b) = NonNull::new(p) else {
            handle_alloc_error(layout)
        };
        b
    }

    /// Take ownership of a buffer from [`Pool::alloc`]: it is freed when the
    /// pool is dropped.
    pub(crate) fn adopt(&mut self, b: Buf, len: usize) {
        self.all.push((b, len));
    }

    /// Number of free buffers.
    pub(crate) fn free_count(&self) -> usize {
        self.nfree
    }

    /// Give back a buffer of `len` samples taken from this pool.
    pub(crate) fn give(&mut self, b: Buf, len: usize) {
        match self.free.iter_mut().find(|(l, _)| *l == len) {
            Some((_, list)) => list.push(b),
            None => self.free.push((len, vec![b])),
        }
        self.nfree += 1;
    }

    /// Bytes allocated for buffers, in use or free.
    #[cfg(test)]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.all.iter().map(|&(_, len)| len * 2).sum()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        for &(b, len) in &self.all {
            // SAFETY: allocated in `take` with this layout, freed once.
            unsafe { dealloc(b.as_ptr() as *mut u8, Self::layout(len)) };
        }
    }
}

/// Copy `src` into `buf` for publishing.
///
/// # Safety
/// `buf` was taken from a pool, has at least `src.len()` samples, and is
/// not published in any slot.
pub(crate) unsafe fn write(buf: Buf, src: &[i16]) {
    // Readers still holding an old pointer to this buffer may be reading it;
    // see the module documentation.
    fence(Ordering::Release);
    let p = buf.as_ptr();
    for (i, &v) in src.iter().enumerate() {
        // SAFETY: i < src.len() <= buffer length.
        unsafe { (*p.add(i)).store(v, Ordering::Relaxed) };
    }
}

#[cfg(test)]
impl Pool {
    /// A free buffer or a new adopted one.
    fn take(&mut self, len: usize) -> Buf {
        self.pop(len).unwrap_or_else(|| {
            let b = Self::alloc(len);
            self.adopt(b, len);
            b
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    /// Fill, evict and refill two slots that trade buffers, while readers
    /// check that every read they accept comes from a single fill. Small
    /// enough for Miri (`cargo +nightly miri test -p htg slots`).
    #[test]
    fn readers_never_accept_torn_chunks() {
        const LEN: usize = 16;
        let rounds: u32 = if cfg!(miri) { 40 } else { 20_000 };
        let pool = Mutex::new(Pool::default());
        let slots = [Slot::new(), Slot::new()];
        let done = AtomicBool::new(false);
        // Chunk contents encode (round, slot): value at offset o is base + o.
        let chunk = |round: u32, s: usize| -> Vec<i16> {
            let base = ((round * 2 + s as u32) % 1000) as i16 * 20;
            (0..LEN as i16).map(|o| base + o).collect()
        };
        std::thread::scope(|sc| {
            for r in 0..2 {
                let (slots, done) = (&slots, &done);
                sc.spawn(move || {
                    let mut accepted = 0u64;
                    while !done.load(Ordering::Relaxed) {
                        for (s, slot) in slots.iter().enumerate() {
                            // SAFETY: offsets < LEN, the pool outlives the scope.
                            if let Some([a, b, c]) = unsafe { slot.read([0, LEN / 2, LEN - 1]) } {
                                assert_eq!(a % 20, 0, "reader {r} slot {s}");
                                assert_eq!(
                                    (a / 20) % 2,
                                    s as i16,
                                    "slot {s} got another slot's chunk"
                                );
                                assert_eq!((b - a, c - a), (LEN as i16 / 2, LEN as i16 - 1));
                                accepted += 1;
                            }
                        }
                        std::hint::spin_loop();
                    }
                    accepted
                });
            }
            for round in 0..rounds {
                for (s, slot) in slots.iter().enumerate() {
                    // Evict, then refill through a buffer that may have
                    // belonged to the other slot.
                    let b = {
                        let mut p = pool.lock().unwrap();
                        if let Some(old) = slot.retire() {
                            p.give(old, LEN);
                        }
                        p.take(LEN)
                    };
                    // SAFETY: `b` came from the pool and is unpublished.
                    unsafe { write(b, &chunk(round, s)) };
                    let _guard = pool.lock().unwrap();
                    slot.publish(b);
                }
            }
            done.store(true, Ordering::Relaxed);
        });
        let p = pool.into_inner().unwrap();
        // Two slots, so at most three buffers were ever needed.
        assert!(p.allocated_bytes() <= 3 * LEN * 2);
    }

    #[test]
    fn retire_and_refbits() {
        let mut pool = Pool::default();
        let s = Slot::new();
        assert!(!s.is_present() && s.retire().is_none());
        // SAFETY: nothing is published, so no buffer is read.
        assert_eq!(unsafe { s.read([0]) }, None);
        let b = pool.take(4);
        // SAFETY: fresh buffer of 4 samples.
        unsafe { write(b, &[1, 2, 3, 4]) };
        s.publish(b);
        assert!(s.take_refbit() && !s.take_refbit());
        // SAFETY: offsets < 4.
        assert_eq!(unsafe { s.read([3, 0]) }, Some([4, 1]));
        assert!(s.take_refbit());
        assert_eq!(s.retire(), Some(b));
        assert!(!s.is_present());
        pool.give(b, 4);
        assert_eq!(pool.take(4), b);
        assert_ne!(pool.take(8), b);
        assert_eq!(pool.allocated_bytes(), 4 * 2 + 8 * 2);
    }
}
