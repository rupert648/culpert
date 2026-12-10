//! `culpert::scope` — sampling-independent span attribution via a
//! culpert-owned thread-local stack.
//!
//! The foundations/tracing adapters read their span identity from the
//! external tracer's thread-local. That means allocation attribution is
//! only as good as the trace-sampling rate of the underlying system. For
//! services that want allocation profiling regardless of trace sampling,
//! this module provides:
//!
//! - [`enter`] — push a scope onto culpert's own thread-local stack,
//!   minting a fresh `SpanId`. Returns an RAII guard whose `Drop` pops.
//! - [`in_scope`] — run a closure inside a named scope.
//! - [`LocalSpanContext`] — a [`SpanContext`](crate::SpanContext) impl
//!   that reads from that thread-local stack. Install this with
//!   [`crate::install`] to use scope-driven attribution.
//!
//! Accepts both `&'static str` (zero allocation) and owned `String` /
//! `Cow<'static, str>` (no need to `Box::leak` dynamic span names!).
//!
//! The `#[culpert::span_fn]` proc-macro (from `culpert-macros`, re-exported
//! at `culpert::span_fn`) is the ergonomic front-end — it wraps sync
//! functions with `let _guard = culpert::scope::enter(name);` and async
//! functions with [`crate::ScopedFuture`] (which enters/exits the scope
//! around each `poll()`).

use crate::span::{SpanContext, SpanId, SpanMetadata};
use parking_lot::RwLock;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

struct ScopeEntry {
    name: Cow<'static, str>,
    parent: Option<SpanId>,
    /// `true` while the owning [`Scope`] or [`ScopedFuture`](crate::ScopedFuture)
    /// is still alive. [`LocalSpanContext::on_snapshot`] only evicts closed
    /// entries (`active == false`), so in-flight spans never lose their names
    /// across snapshots.
    active: bool,
}

/// Global metadata for scopes opened by [`enter`] / [`mint`]. Closed entries
/// are evicted automatically on every `culpert::snapshot()`.
static METADATA: LazyLock<RwLock<HashMap<SpanId, ScopeEntry>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Monotonic SpanId source. Starts at 1 so `NonZeroU64::new` always succeeds.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Per-thread stack of currently-entered scope ids. Top of stack is
    /// the "current span" for the calling thread.
    static STACK: RefCell<Vec<SpanId>> = const { RefCell::new(Vec::new()) };
}

/// RAII guard returned by [`enter`] / [`enter_preregistered`]. Pops the
/// thread-local stack on drop.
#[must_use = "scope is popped on drop; bind to a let _guard = ... variable"]
pub struct Scope {
    /// If `Some(id)`, this guard owns the span lifecycle and marks it closed
    /// on drop so the next snapshot can evict its metadata.
    close_id: Option<SpanId>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        let _reentry = crate::sampler::enter_reentry_zone();
        let _ = STACK.try_with(|s| {
            // try_borrow_mut: tolerate the unlikely case of dropping during
            // a (mid-)borrow on the same thread — safer than panicking.
            if let Ok(mut v) = s.try_borrow_mut() {
                v.pop();
            }
        });
        if let Some(id) = self.close_id {
            close(id);
        }
    }
}

/// Mark a preregistered span (such as one owned by [`crate::ScopedFuture`])
/// as closed so the next snapshot can evict its metadata.
pub(crate) fn close(id: SpanId) {
    let _reentry = crate::sampler::enter_reentry_zone();
    if let Some(entry) = METADATA.write().get_mut(&id) {
        entry.active = false;
    }
}

/// Open a new culpert scope on the calling thread. The returned [`Scope`]
/// guard must be held for the duration of the work to attribute to this
/// span; allocations on this thread between `enter` and the guard's drop
/// are tagged with the minted [`SpanId`].
///
/// Accepts `&'static str` (zero heap allocation for the name), `String`, or
/// `Cow<'static, str>`.
pub fn enter(name: impl Into<Cow<'static, str>>) -> Scope {
    // Suppress sampling for the duration of our own bookkeeping so culpert's
    // own HashMap/Vec growth never pollutes the parent span.
    let _reentry = crate::sampler::enter_reentry_zone();

    let raw = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let id = NonZeroU64::new(raw).expect("NEXT_ID starts at 1, only increments");

    let parent = STACK.with(|s| s.borrow().last().copied());
    let name = name.into();

    {
        let mut meta = METADATA.write();
        meta.entry(id).or_insert(ScopeEntry {
            name,
            parent,
            active: true,
        });
    }

    STACK.with(|s| s.borrow_mut().push(id));
    Scope { close_id: Some(id) }
}

/// Run closure `f` inside a named culpert scope and return its result.
#[inline]
pub fn in_scope<R>(name: impl Into<Cow<'static, str>>, f: impl FnOnce() -> R) -> R {
    let _guard = enter(name);
    f()
}

/// Mint a fresh [`SpanId`], capture the caller's current span as the
/// parent, and register the metadata — but do **not** push onto the
/// thread-local stack.
///
/// This is the "construction-time" half of the async story: call it once
/// when building a [`ScopedFuture`](crate::ScopedFuture), then use
/// [`enter_preregistered`] on each `poll` to push/pop the already-minted
/// ID.
///
/// Returns `(span_id, parent)`.
pub fn mint(name: impl Into<Cow<'static, str>>) -> (SpanId, Option<SpanId>) {
    let _reentry = crate::sampler::enter_reentry_zone();

    let raw = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let id = NonZeroU64::new(raw).expect("NEXT_ID starts at 1, only increments");

    let parent = STACK.with(|s| s.borrow().last().copied());
    let name = name.into();

    {
        let mut meta = METADATA.write();
        meta.entry(id).or_insert(ScopeEntry {
            name,
            parent,
            active: true,
        });
    }

    (id, parent)
}

/// Mint a fresh [`SpanId`] with an explicit parent (instead of reading
/// the thread-local stack), register the metadata, and do **not** push
/// onto the stack.
pub fn mint_with_parent(name: impl Into<Cow<'static, str>>, parent: Option<SpanId>) -> SpanId {
    let _reentry = crate::sampler::enter_reentry_zone();

    let raw = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let id = NonZeroU64::new(raw).expect("NEXT_ID starts at 1, only increments");
    let name = name.into();

    {
        let mut meta = METADATA.write();
        meta.entry(id).or_insert(ScopeEntry {
            name,
            parent,
            active: true,
        });
    }

    id
}

/// Push an already-registered [`SpanId`] onto the calling thread's scope
/// stack. Returns an RAII [`Scope`] guard that pops on drop (without
/// closing the span's metadata, since the caller manages its lifetime).
pub fn enter_preregistered(id: SpanId) -> Scope {
    let _reentry = crate::sampler::enter_reentry_zone();
    STACK.with(|s| s.borrow_mut().push(id));
    Scope { close_id: None }
}

/// [`SpanContext`] implementation that reads from culpert's own
/// thread-local scope stack. Pair with [`enter`] (or the
/// `#[culpert::span_fn]` macro) for sampling-independent attribution.
#[derive(Default)]
pub struct LocalSpanContext {
    _priv: (),
}

impl LocalSpanContext {
    pub fn new() -> Self {
        Self { _priv: () }
    }

    /// Drop the entire in-process metadata cache, including active entries.
    pub fn clear_metadata(&self) {
        METADATA.write().clear();
    }
}

impl SpanContext for LocalSpanContext {
    fn current_span(&self) -> Option<SpanId> {
        STACK
            .try_with(|s| s.try_borrow().ok().and_then(|v| v.last().copied()))
            .ok()
            .flatten()
    }

    fn metadata(&self, span: SpanId) -> Option<SpanMetadata> {
        METADATA.read().get(&span).map(|e| SpanMetadata {
            name: e.name.to_string(),
            parent: e.parent,
        })
    }

    fn on_snapshot(&self) {
        // Evict every span that has already closed while keeping still-active
        // spans intact so long-lived scopes never turn into `<unknown:ID>`
        // across snapshots.
        METADATA.write().retain(|_, entry| entry.active);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_span_is_top_of_stack() {
        let ctx = LocalSpanContext::new();
        assert_eq!(ctx.current_span(), None);

        let g1 = enter("first");
        let id1 = ctx.current_span().expect("first scope visible");
        assert_eq!(ctx.metadata(id1).unwrap().name, "first");
        assert_eq!(ctx.metadata(id1).unwrap().parent, None);

        let g2 = enter(format!("second_{}", 2));
        let id2 = ctx.current_span().expect("second scope visible");
        assert_ne!(id1, id2);
        assert_eq!(ctx.metadata(id2).unwrap().name, "second_2");
        assert_eq!(ctx.metadata(id2).unwrap().parent, Some(id1));

        drop(g2);
        assert_eq!(ctx.current_span(), Some(id1));

        // on_snapshot evicts closed g2 but keeps active g1!
        ctx.on_snapshot();
        assert!(ctx.metadata(id2).is_none());
        assert_eq!(ctx.metadata(id1).unwrap().name, "first");

        drop(g1);
        assert_eq!(ctx.current_span(), None);
        ctx.on_snapshot();
        assert!(ctx.metadata(id1).is_none());
    }
}
