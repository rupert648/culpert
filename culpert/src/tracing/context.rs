//! [`TracingSpanContext`] — `culpert::SpanContext` impl backed by
//! `tracing::Span::current()` for the hot-path id lookup and the shared
//! metadata map filled by [`super::CulpertLayer`] for snapshot-time
//! metadata.

use super::shared::Shared;
use crate::{SpanContext, SpanId, SpanMetadata};
use std::num::NonZeroU64;
use std::sync::Arc;

/// [`crate::SpanContext`] implementation backed by the `tracing` crate.
///
/// Use [`super::install`] / [`super::install_with_config`] for the typical
/// case. Construct directly only if you need to wire culpert manually
/// (e.g. a composite SpanContext mixing tracing + foundations).
pub struct TracingSpanContext {
    shared: Arc<Shared>,
}

impl TracingSpanContext {
    pub(crate) fn from_shared(shared: Arc<Shared>) -> Self {
        Self { shared }
    }
}

impl SpanContext for TracingSpanContext {
    fn current_span(&self) -> Option<SpanId> {
        let id = ::tracing::Span::current().id()?;
        NonZeroU64::new(id.into_u64())
    }

    fn metadata(&self, span: SpanId) -> Option<SpanMetadata> {
        self.shared
            .metadata
            .read()
            .get(&span)
            .map(|e| e.meta.clone())
    }

    fn on_snapshot(&self) {
        // Evict only spans that have already closed so in-flight spans never
        // lose their names across snapshots.
        self.shared.metadata.write().retain(|_, e| !e.closed);
    }
}
