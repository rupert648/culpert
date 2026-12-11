//! Shared metadata state for the layer + the SpanContext.
//!
//! Singleton via `OnceLock` so [`super::layer`] and [`super::install`] are
//! order-independent (and idempotent — calling either twice returns the
//! same backing store).

use crate::{SpanId, SpanMetadata};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

pub(crate) struct TracingSpanEntry {
    pub(crate) meta: SpanMetadata,
    pub(crate) closed: bool,
}

#[derive(Default)]
pub(crate) struct Shared {
    /// Filled by `CulpertLayer::on_new_span`, marked closed by `on_close`,
    /// and pruned of closed entries on `TracingSpanContext::on_snapshot`.
    pub(crate) metadata: RwLock<HashMap<SpanId, TracingSpanEntry>>,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

/// Borrow the process-global shared state, lazily initialising on first use.
pub(crate) fn shared() -> &'static Arc<Shared> {
    SHARED.get_or_init(|| Arc::new(Shared::default()))
}
