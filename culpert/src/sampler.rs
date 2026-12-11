//! Hot-path observer: invoked by [`TrackingAllocator`](crate::TrackingAllocator)
//! on every successful allocation / deallocation / reallocation.
//!
//! Fast path (99.99% of allocations):
//! 1. Single relaxed `ACTIVE` check.
//! 2. Single thread-local lookup (`TRACKER`): check `in_tracker`, update
//!    single-writer exact counters (plain relaxed load+store, zero atomic
//!    RMWs), decrement `bytes_until_next_sample` cell.
//! 3. If `> 0`, return immediately — zero mutexes, zero `Arc::clone`, zero
//!    atomic RMWs.
//!
//! Slow path (`#[cold]`): only entered on first allocation of a thread or
//! when the geometric sample countdown crosses zero. Captures the current
//! span + stack and pushes a [`RawSample`] into the thread's sample buffer.

use crate::sample::RawSample;
use crate::thread_state::ThreadHandle;
use crate::{global, rng, stack_capture};
use std::cell::{Cell, OnceCell};

/// Combined per-thread hot-path state + thread-slot owner.
///
/// Keeping `in_tracker`, `bytes_until_next_sample`, and `handle` inside a
/// single `thread_local!` eliminates any TLS destruction-order hazard on
/// thread exit and keeps the hot path to a single TLS access.
struct LocalTracker {
    in_tracker: Cell<bool>,
    bytes_until_next_sample: Cell<i64>,
    handle: OnceCell<ThreadHandle>,
}

impl LocalTracker {
    const fn new() -> Self {
        Self {
            in_tracker: Cell::new(false),
            bytes_until_next_sample: Cell::new(0),
            handle: OnceCell::new(),
        }
    }
}

thread_local! {
    static TRACKER: LocalTracker = const { LocalTracker::new() };
}

/// Entry point from [`TrackingAllocator::alloc`](crate::TrackingAllocator)
/// and `alloc_zeroed`.
#[inline]
pub(crate) fn observe(bytes: u64) {
    if !global::is_active() {
        return;
    }
    let _ = TRACKER.try_with(|t| {
        if t.in_tracker.get() {
            return;
        }
        if let Some(handle) = t.handle.get() {
            handle.inner.counters.record_alloc(bytes);
            let remaining = t.bytes_until_next_sample.get().saturating_sub(bytes as i64);
            if remaining > 0 {
                t.bytes_until_next_sample.set(remaining);
                return;
            }
        }
        observe_slow(t, bytes, true);
    });
}

/// Entry point from [`TrackingAllocator::dealloc`](crate::TrackingAllocator).
///
/// Never initializes TLS or allocates; only updates the thread's exact
/// deallocation counters if this thread has already been registered.
#[inline]
pub(crate) fn observe_dealloc(bytes: u64) {
    if !global::is_active() {
        return;
    }
    let _ = TRACKER.try_with(|t| {
        if !t.in_tracker.get() {
            if let Some(handle) = t.handle.get() {
                handle.inner.counters.record_dealloc(bytes);
            }
        }
    });
}

/// Entry point from [`TrackingAllocator::realloc`](crate::TrackingAllocator).
///
/// Treats realloc-grow as an allocation of the positive delta (without
/// incrementing `alloc_count`), and realloc-shrink as a deallocation of the
/// negative delta (without incrementing `dealloc_count`).
#[inline]
pub(crate) fn observe_realloc(old_size: u64, new_size: u64) {
    if !global::is_active() {
        return;
    }
    if new_size > old_size {
        let delta = new_size - old_size;
        let _ = TRACKER.try_with(|t| {
            if t.in_tracker.get() {
                return;
            }
            if let Some(handle) = t.handle.get() {
                handle.inner.counters.record_realloc_grow(delta);
                let remaining = t.bytes_until_next_sample.get().saturating_sub(delta as i64);
                if remaining > 0 {
                    t.bytes_until_next_sample.set(remaining);
                    return;
                }
            }
            observe_slow(t, delta, false);
        });
    } else if old_size > new_size {
        let delta = old_size - new_size;
        let _ = TRACKER.try_with(|t| {
            if !t.in_tracker.get() {
                if let Some(handle) = t.handle.get() {
                    handle.inner.counters.record_realloc_shrink(delta);
                }
            }
        });
    }
}

/// Cold path: handles first-time thread registration and sampled allocations.
#[cold]
#[inline(never)]
fn observe_slow(t: &LocalTracker, bytes: u64, count_as_new_alloc: bool) {
    let prior = t.in_tracker.replace(true);
    if prior {
        return;
    }
    let _reset = ReentryReset { prior: false };

    let Some(profiler) = global::profiler() else {
        return;
    };

    let rate = profiler.config.rate_bytes;

    // First-time init for this thread: allocate ThreadHandle, draw initial
    // geometric countdown (unbiased for short-lived threads!), and record the
    // triggering allocation's exact counters.
    let handle = if let Some(h) = t.handle.get() {
        h
    } else {
        let h = t.handle.get_or_init(|| ThreadHandle::new(&profiler.config));
        if count_as_new_alloc {
            h.inner.counters.record_alloc(bytes);
        } else {
            h.inner.counters.record_realloc_grow(bytes);
        }
        let initial = rng::geometric_interval(rate) as i64;
        let remaining = initial.saturating_sub(bytes as i64);
        if remaining > 0 {
            t.bytes_until_next_sample.set(remaining);
            return;
        }
        h
    };

    // Go / jemalloc-style geometric sampling: reset the countdown to a fresh
    // Geometric(1/rate) draw rather than carrying over negative debt from a
    // huge alloc. Bernstein correction in the aggregator unbiases each sample.
    t.bytes_until_next_sample
        .set(rng::geometric_interval(rate) as i64);

    let span = profiler.ctx.current_span();
    let frames = stack_capture::capture(
        profiler.config.stack_capture_strategy,
        profiler.config.stack_depth,
    );

    handle.inner.state.lock().try_push(RawSample {
        span,
        bytes,
        frames,
    });
}

/// RAII guard that raises the per-thread reentrancy flag for the duration of
/// a critical section, restoring its previous value on drop.
///
/// Used by the snapshot path and `culpert::scope` bookkeeping to prevent
/// culpert's own internal allocations from recursing into `observe` or
/// polluting user span totals.
pub(crate) fn enter_reentry_zone() -> ReentryReset {
    let prior = TRACKER
        .try_with(|t| t.in_tracker.replace(true))
        .unwrap_or(true);
    ReentryReset { prior }
}

pub(crate) struct ReentryReset {
    prior: bool,
}

impl Drop for ReentryReset {
    fn drop(&mut self) {
        let prior = self.prior;
        let _ = TRACKER.try_with(|t| t.in_tracker.set(prior));
    }
}
