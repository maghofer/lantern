//! Reused frame buffers.
//!
//! Writing into freshly allocated memory is slow on Windows: every 4 KB page faults and is zeroed
//! by the kernel on first touch. A 12 MB 4K frame took 3.6 ms to fill fresh, 0.4 ms when the
//! buffer was reused, and fresh fills topped out at ~690 per second for the whole process. Once
//! the cache is full, every new frame evicts one of (usually) the same size, so a dropped
//! [`crate::RawImage`] gives its buffer back here ([`give`]) and the next read or decode takes it
//! ([`take`]) instead of asking Windows for new memory.
//!
//! The pool keeps at most [`MAX_BYTES`]; small buffers are left to the allocator (cheap anyway).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Buffers smaller than this are not pooled.
pub const MIN_BYTES: usize = 1 << 20;
/// The pool holds at most this much (beyond the cache budget). Steady playback with a full
/// cache needed ~200 MB (frames given back as fast as new ones are read); the rest only matters
/// after a session closes.
pub const MAX_BYTES: usize = 512 << 20;

struct Pool {
    buffers: Vec<Vec<u8>>,
    bytes: usize,
}

static POOL: Mutex<Pool> = Mutex::new(Pool { buffers: Vec::new(), bytes: 0 });
static REUSED: AtomicU64 = AtomicU64::new(0);
static FRESH: AtomicU64 = AtomicU64::new(0);

/// An empty buffer with room for at least `capacity` bytes: a pooled one if one fits (at most
/// 1/8 larger, so the cache does not count much unused room), else a new one.
pub fn take(capacity: usize) -> Vec<u8> {
    if capacity >= MIN_BYTES {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let limit = capacity + capacity / 8;
        let best = pool.buffers.iter().enumerate().filter(|(_, b)| (capacity..=limit).contains(&b.capacity())).min_by_key(|(_, b)| b.capacity()).map(|(i, _)| i);
        if let Some(i) = best {
            let b = pool.buffers.swap_remove(i);
            pool.bytes -= b.capacity();
            drop(pool);
            REUSED.fetch_add(1, Ordering::Relaxed);
            return b;
        }
        FRESH.fetch_add(1, Ordering::Relaxed);
    }
    Vec::with_capacity(capacity)
}

/// Hand a buffer back for reuse (contents are discarded). Dropped instead if it is small or the
/// pool is full.
pub fn give(mut buf: Vec<u8>) {
    let cap = buf.capacity();
    if cap < MIN_BYTES {
        return;
    }
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.bytes + cap > MAX_BYTES {
        return;
    }
    buf.clear();
    pool.bytes += cap;
    pool.buffers.push(buf);
}

/// Pool counters: buffers reused and freshly allocated (of pooled size) since start, and bytes
/// held now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub reused: u64,
    pub fresh: u64,
    pub held_bytes: usize,
}

pub fn stats() -> Stats {
    let held_bytes = POOL.lock().unwrap_or_else(|e| e.into_inner()).bytes;
    Stats { reused: REUSED.load(Ordering::Relaxed), fresh: FRESH.load(Ordering::Relaxed), held_bytes }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: the pool is process-wide, and tests run in parallel.
    #[test]
    fn buffers_come_back_by_size() {
        let a = take(3 << 20);
        let ptr = a.as_ptr();
        assert!(a.capacity() >= 3 << 20 && a.is_empty());
        give(a);
        // Too big for a 2 MB request (more than 1/8 extra), right for 3 MB.
        let b = take(2 << 20);
        assert_ne!(b.as_ptr(), ptr);
        let c = take(3 << 20);
        assert_eq!(c.as_ptr(), ptr, "reused");
        // Small buffers are not pooled.
        give(Vec::with_capacity(1000));
        assert!(stats().reused >= 1);
        drop((b, c));
    }
}
