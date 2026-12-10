//! Process-global profiler handle. The [`TrackingAllocator`](crate::TrackingAllocator)
//! looks this up on every alloc; if it's inactive, the allocator is a pure
//! forwarder.

use crate::aggregator::{self, Profile};
use crate::config::Config;
use crate::span::SpanContext;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

pub(crate) struct Profiler {
    pub(crate) config: Config,
    pub(crate) ctx: Box<dyn SpanContext>,
}

static PROFILER: OnceLock<Profiler> = OnceLock::new();

/// Fast hot-path gate: `true` only after [`install`] completes and before
/// [`shutdown`] / `atexit`. Lets the allocator fast path bail in a single
/// relaxed atomic load both before install and after shutdown.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Start timestamp of the current profiling window (set at `install`, reset
/// on each `snapshot`).
static WINDOW_START: Mutex<Option<Instant>> = Mutex::new(None);

/// Serializes concurrent `snapshot()` calls so counter deltas and buffer
/// drains never race.
static SNAPSHOT_LOCK: Mutex<()> = Mutex::new(());

/// Borrow the installed profiler, if any.
#[inline]
pub(crate) fn profiler() -> Option<&'static Profiler> {
    PROFILER.get()
}

/// Fast check for whether allocation observation is currently active.
#[inline(always)]
pub(crate) fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Borrowed access to the installed config, if any.
#[allow(dead_code)] // reserved for future internal use
pub(crate) fn config() -> Option<&'static Config> {
    PROFILER.get().map(|p| &p.config)
}

pub(crate) fn shutdown() {
    ACTIVE.store(false, Ordering::Release);
}

extern "C" fn culpert_atexit() {
    ACTIVE.store(false, Ordering::Release);
}

// Bind directly to the C runtime's `atexit` so we don't pull in the
// `libc` crate for one declaration. Available on every host the Rust
// compiler targets.
unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

/// Keeps allocation profiling active.
///
/// Dropping this guard stops the allocator observer before application and
/// thread-local teardown can begin. Keep it alive for as long as allocations
/// should be recorded.
///
/// Optionally call [`ProfilerGuard::write_pprof_on_drop`] to automatically
/// snapshot and write a gzipped `.pb.gz` profile when the guard is dropped.
#[must_use = "keep this guard alive while profiling"]
pub struct ProfilerGuard {
    output_path: Option<PathBuf>,
}

impl ProfilerGuard {
    /// Automatically take a snapshot and write a gzipped pprof profile to
    /// `path` when this guard is dropped (before shutting down the profiler).
    ///
    /// Parent directories are created automatically. Errors during drop are
    /// reported to stderr rather than panicking inside `Drop`.
    pub fn write_pprof_on_drop(mut self, path: impl Into<PathBuf>) -> Self {
        self.output_path = Some(path.into());
        self
    }
}

impl Drop for ProfilerGuard {
    fn drop(&mut self) {
        if let Some(path) = self.output_path.take() {
            let profile = snapshot();
            if let Err(err) = profile.write_pprof_gzipped(&path) {
                let _reentry = crate::sampler::enter_reentry_zone();
                eprintln!(
                    "[culpert] failed to write profile on drop to {}: {err}",
                    path.display()
                );
            }
        }
        shutdown();
    }
}

/// Install the profiler. Should be called once at service startup, after
/// any global lifecycle (e.g. `foundations::telemetry::init`) the
/// [`SpanContext`] depends on.
///
/// Returns a [`ProfilerGuard`] that must remain alive while profiling. Dropping
/// it permanently stops allocation observation for this process.
///
/// Registers a `libc::atexit` handler that flips an internal
/// active flag so the observer can bail during process
/// teardown, avoiding recursive-mutex deadlocks in thread-local destructors.
///
/// Panics if called more than once. This mirrors `foundations::telemetry::init`.
#[track_caller]
pub fn install<C: SpanContext>(ctx: C, config: Config) -> ProfilerGuard {
    // Suppress observation during install itself.
    let _reentry = crate::sampler::enter_reentry_zone();

    crate::debug::dbglog!(
        "install: rate_bytes={}, stack_depth={}, buffer_capacity={}",
        config.rate_bytes,
        config.stack_depth,
        config.buffer_capacity
    );
    let profiler = Profiler {
        config,
        ctx: Box::new(ctx),
    };
    if PROFILER.set(profiler).is_err() {
        panic!("culpert::install called more than once");
    }
    *WINDOW_START.lock() = Some(Instant::now());
    // SAFETY: `atexit` is part of the C runtime, always linked. Calling
    // it with an `extern "C"` fn-pointer that has the documented `() -> ()`
    // signature is sound.
    unsafe {
        atexit(culpert_atexit);
    }
    ACTIVE.store(true, Ordering::Release);

    ProfilerGuard { output_path: None }
}

/// Take a destructive snapshot of accumulated samples. Returns an empty
/// profile if no profiler is installed.
pub fn snapshot() -> Profile {
    crate::debug::dbglog!("snapshot: entry");
    // Hold the per-thread reentrancy guard for the entire snapshot. Any
    // allocation performed during the snapshot — Vec growth, backtrace
    // symbol resolution, HashMap rehashes — will recurse into `observe()`
    // and short-circuit immediately, instead of trying to acquire a
    // per-thread Mutex this snapshot may already be holding.
    let _reentry = crate::sampler::enter_reentry_zone();
    let _serial = SNAPSHOT_LOCK.lock();

    let Some(p) = profiler() else {
        crate::debug::dbglog!("snapshot: no profiler installed, returning empty");
        return Profile::default();
    };

    let now = Instant::now();
    let duration_nanos = {
        let mut start = WINDOW_START.lock();
        let elapsed = start
            .map(|t| now.saturating_duration_since(t).as_nanos())
            .unwrap_or(0);
        *start = Some(now);
        elapsed.min(u64::MAX as u128) as u64
    };

    let profile = aggregator::snapshot(&p.config, &*p.ctx, duration_nanos);
    crate::debug::dbglog!(
        "snapshot: exit, {} entries, {} spans, {} dropped",
        profile.entries.len(),
        profile.spans.len(),
        profile.dropped_samples
    );
    profile
}
