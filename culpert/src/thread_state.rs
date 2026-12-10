//! Per-thread sample buffer + lock-free single-writer exact counters +
//! global registry of weak handles + a "deceased threads" queue for samples
//! orphaned by thread exit.
//!
//! Lifecycle:
//!
//! 1. First allocation on a thread: lazily allocate an `Arc<ThreadSlot>`,
//!    wrap it in a [`ThreadHandle`] kept inside `sampler`'s thread-local
//!    `LocalTracker`, and register a `Weak` in the global registry.
//!    The hot non-sampling path updates the single-writer [`ThreadCounters`]
//!    with plain relaxed load+store (zero atomic RMWs, zero mutexes, zero
//!    `Arc::clone`).
//! 2. [`crate::snapshot`] walks the registry, upgrades each `Weak`, drains
//!    live thread buffers + computes exact counter deltas, and prunes dead
//!    entries.
//! 3. On thread exit, [`ThreadHandle::drop`] salvages any leftover samples,
//!    dropped-sample counts, and exact counter deltas into the deceased
//!    queues so short-lived worker threads are never lost.

use crate::config::Config;
use crate::sample::RawSample;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

/// Exact process-wide allocation/deallocation counters over a snapshot window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExactTotals {
    pub(crate) alloc_bytes: u64,
    pub(crate) alloc_count: u64,
    pub(crate) dealloc_bytes: u64,
    pub(crate) dealloc_count: u64,
}

/// Cache-line-aligned per-thread monotonic counters.
///
/// Written exclusively by the owning thread using `load(Relaxed)` +
/// `store(Relaxed)` — which compiles to plain non-atomic instructions on
/// x86_64 and aarch64 while remaining 100% data-race-free for concurrent
/// readers in [`drain_all`].
#[repr(align(64))]
pub(crate) struct ThreadCounters {
    alloc_bytes: AtomicU64,
    alloc_count: AtomicU64,
    dealloc_bytes: AtomicU64,
    dealloc_count: AtomicU64,
}

impl ThreadCounters {
    const fn new() -> Self {
        Self {
            alloc_bytes: AtomicU64::new(0),
            alloc_count: AtomicU64::new(0),
            dealloc_bytes: AtomicU64::new(0),
            dealloc_count: AtomicU64::new(0),
        }
    }

    #[inline(always)]
    pub(crate) fn record_alloc(&self, bytes: u64) {
        let b = self.alloc_bytes.load(Ordering::Relaxed);
        self.alloc_bytes
            .store(b.wrapping_add(bytes), Ordering::Relaxed);
        let c = self.alloc_count.load(Ordering::Relaxed);
        self.alloc_count.store(c.wrapping_add(1), Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn record_dealloc(&self, bytes: u64) {
        let b = self.dealloc_bytes.load(Ordering::Relaxed);
        self.dealloc_bytes
            .store(b.wrapping_add(bytes), Ordering::Relaxed);
        let c = self.dealloc_count.load(Ordering::Relaxed);
        self.dealloc_count
            .store(c.wrapping_add(1), Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn record_realloc_grow(&self, delta_bytes: u64) {
        let b = self.alloc_bytes.load(Ordering::Relaxed);
        self.alloc_bytes
            .store(b.wrapping_add(delta_bytes), Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn record_realloc_shrink(&self, delta_bytes: u64) {
        let b = self.dealloc_bytes.load(Ordering::Relaxed);
        self.dealloc_bytes
            .store(b.wrapping_add(delta_bytes), Ordering::Relaxed);
    }

    fn load_all(&self) -> ExactTotals {
        ExactTotals {
            alloc_bytes: self.alloc_bytes.load(Ordering::Relaxed),
            alloc_count: self.alloc_count.load(Ordering::Relaxed),
            dealloc_bytes: self.dealloc_bytes.load(Ordering::Relaxed),
            dealloc_count: self.dealloc_count.load(Ordering::Relaxed),
        }
    }
}

pub(crate) struct ThreadSlot {
    pub(crate) counters: ThreadCounters,
    pub(crate) state: Mutex<ThreadState>,
}

pub(crate) struct ThreadState {
    /// Sample buffer. Pre-allocated to `buffer_capacity`; once full, further
    /// samples are dropped and counted in `dropped_samples`.
    pub(crate) samples: Vec<RawSample>,
    /// Cumulative dropped-sample count for this thread (since last drain).
    pub(crate) dropped_samples: u64,
    /// Cached for the buffer overflow check.
    buffer_capacity: usize,
    /// Snapshot watermark for monotonic [`ThreadCounters`]. Only accessed
    /// while holding `ThreadSlot::state`.
    last_counters: ExactTotals,
}

impl ThreadState {
    fn new(config: &Config) -> Self {
        Self {
            samples: Vec::with_capacity(config.buffer_capacity),
            dropped_samples: 0,
            buffer_capacity: config.buffer_capacity,
            last_counters: ExactTotals::default(),
        }
    }

    pub(crate) fn try_push(&mut self, s: RawSample) {
        if self.samples.len() >= self.buffer_capacity {
            self.dropped_samples = self.dropped_samples.saturating_add(1);
            return;
        }
        self.samples.push(s);
    }

    fn take_counter_delta(&mut self, counters: &ThreadCounters) -> ExactTotals {
        let cur = counters.load_all();
        let delta = ExactTotals {
            alloc_bytes: cur.alloc_bytes.wrapping_sub(self.last_counters.alloc_bytes),
            alloc_count: cur.alloc_count.wrapping_sub(self.last_counters.alloc_count),
            dealloc_bytes: cur
                .dealloc_bytes
                .wrapping_sub(self.last_counters.dealloc_bytes),
            dealloc_count: cur
                .dealloc_count
                .wrapping_sub(self.last_counters.dealloc_count),
        };
        self.last_counters = cur;
        delta
    }
}

/// Wrapper that owns the per-thread `Arc<ThreadSlot>` and runs salvage logic
/// on thread exit. Held inside `sampler`'s thread-local `LocalTracker`.
pub(crate) struct ThreadHandle {
    pub(crate) inner: Arc<ThreadSlot>,
}

impl ThreadHandle {
    pub(crate) fn new(config: &Config) -> Self {
        crate::debug::dbglog!("registering new thread state");
        let arc = Arc::new(ThreadSlot {
            counters: ThreadCounters::new(),
            state: Mutex::new(ThreadState::new(config)),
        });
        REGISTRY.lock().push(Arc::downgrade(&arc));
        Self { inner: arc }
    }
}

impl Drop for ThreadHandle {
    fn drop(&mut self) {
        // Hold the reentrancy guard for the duration of the salvage. Any
        // allocation we trigger here (locking, Vec growth in DECEASED) would
        // otherwise re-enter `observe()` during TLS teardown.
        let _reentry = crate::sampler::enter_reentry_zone();

        let (samples, dropped, delta) = {
            let mut st = self.inner.state.lock();
            let delta = st.take_counter_delta(&self.inner.counters);
            (
                std::mem::take(&mut st.samples),
                std::mem::replace(&mut st.dropped_samples, 0),
                delta,
            )
        };

        crate::debug::dbglog!(
            "thread exit: salvaging {} samples ({} dropped) into deceased queue",
            samples.len(),
            dropped
        );

        if !samples.is_empty() {
            let mut dec = DECEASED_SAMPLES.lock();
            dec.extend(samples);
        }
        if dropped > 0 {
            DECEASED_DROPPED.fetch_add(dropped, Ordering::Relaxed);
        }
        if delta.alloc_bytes > 0 {
            DECEASED_ALLOC_BYTES.fetch_add(delta.alloc_bytes, Ordering::Relaxed);
        }
        if delta.alloc_count > 0 {
            DECEASED_ALLOC_COUNT.fetch_add(delta.alloc_count, Ordering::Relaxed);
        }
        if delta.dealloc_bytes > 0 {
            DECEASED_DEALLOC_BYTES.fetch_add(delta.dealloc_bytes, Ordering::Relaxed);
        }
        if delta.dealloc_count > 0 {
            DECEASED_DEALLOC_COUNT.fetch_add(delta.dealloc_count, Ordering::Relaxed);
        }
    }
}

/// Registry of weak handles to every per-thread state still alive.
pub(crate) static REGISTRY: Mutex<Vec<Weak<ThreadSlot>>> = Mutex::new(Vec::new());

/// Samples salvaged from threads that have exited since the last drain.
static DECEASED_SAMPLES: Mutex<Vec<RawSample>> = Mutex::new(Vec::new());

/// Dropped-sample count salvaged from exited threads.
static DECEASED_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Exact counters salvaged from exited threads.
static DECEASED_ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static DECEASED_ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static DECEASED_DEALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static DECEASED_DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);

/// Drain every live thread's samples + the deceased queue into `out`. Returns
/// `(dropped_samples, exact_totals)`.
pub(crate) fn drain_all(out: &mut Vec<RawSample>) -> (u64, ExactTotals) {
    crate::debug::dbglog!("drain_all: start");

    // Snapshot weaks under a brief REGISTRY lock; iterate without it so that
    // other threads can keep registering during a long drain.
    let weaks: Vec<Weak<ThreadSlot>> = {
        let reg = REGISTRY.lock();
        crate::debug::dbglog!("drain_all: registry size = {}", reg.len());
        reg.iter().cloned().collect()
    };

    let mut dropped_total: u64 = 0;
    let mut totals = ExactTotals::default();
    let mut alive_count = 0;
    let mut dead_count = 0;

    for weak in &weaks {
        if let Some(arc) = weak.upgrade() {
            alive_count += 1;
            let mut st = arc.state.lock();
            let n = st.samples.len();
            out.append(&mut st.samples);
            dropped_total = dropped_total.saturating_add(st.dropped_samples);
            st.dropped_samples = 0;

            let delta = st.take_counter_delta(&arc.counters);
            totals.alloc_bytes = totals.alloc_bytes.saturating_add(delta.alloc_bytes);
            totals.alloc_count = totals.alloc_count.saturating_add(delta.alloc_count);
            totals.dealloc_bytes = totals.dealloc_bytes.saturating_add(delta.dealloc_bytes);
            totals.dealloc_count = totals.dealloc_count.saturating_add(delta.dealloc_count);

            crate::debug::dbglog!("drain_all: drained {} samples from a live thread", n);
        } else {
            dead_count += 1;
        }
    }

    // Drain salvaged samples from threads that exited.
    let salvaged = {
        let mut dec = DECEASED_SAMPLES.lock();
        let n = dec.len();
        out.extend(dec.drain(..));
        n
    };
    let salvaged_dropped = DECEASED_DROPPED.swap(0, Ordering::Relaxed);
    dropped_total = dropped_total.saturating_add(salvaged_dropped);

    totals.alloc_bytes = totals
        .alloc_bytes
        .saturating_add(DECEASED_ALLOC_BYTES.swap(0, Ordering::Relaxed));
    totals.alloc_count = totals
        .alloc_count
        .saturating_add(DECEASED_ALLOC_COUNT.swap(0, Ordering::Relaxed));
    totals.dealloc_bytes = totals
        .dealloc_bytes
        .saturating_add(DECEASED_DEALLOC_BYTES.swap(0, Ordering::Relaxed));
    totals.dealloc_count = totals
        .dealloc_count
        .saturating_add(DECEASED_DEALLOC_COUNT.swap(0, Ordering::Relaxed));

    crate::debug::dbglog!(
        "drain_all: salvaged {} samples ({} dropped) from deceased queue",
        salvaged,
        salvaged_dropped
    );

    // Prune dead Weaks if any.
    if dead_count > 0 {
        let mut reg = REGISTRY.lock();
        reg.retain(|w| w.upgrade().is_some());
    }

    crate::debug::dbglog!(
        "drain_all: done, alive={}, dead={}, total_samples={}, dropped={}",
        alive_count,
        dead_count,
        out.len(),
        dropped_total
    );
    (dropped_total, totals)
}
