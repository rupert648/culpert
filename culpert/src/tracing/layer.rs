//! [`CulpertLayer`] — `tracing_subscriber::Layer` that snapshots span
//! metadata at creation time and marks spans closed on close so active
//! spans survive snapshots while closed spans are evicted cleanly.

use super::shared::{Shared, TracingSpanEntry};
use crate::{SpanId, SpanMetadata};
use ::tracing::span::{Attributes, Id};
use ::tracing_subscriber::layer::Context;
use ::tracing_subscriber::registry::LookupSpan;
use ::tracing_subscriber::Layer;
use std::num::NonZeroU64;
use std::sync::Arc;

/// Subscriber layer that records each span's `name` and parent `SpanId` in
/// culpert's shared metadata map.
///
/// Construct via [`super::layer()`]; compose with whatever other
/// `tracing_subscriber::Layer`s you use.
pub struct CulpertLayer {
    shared: Arc<Shared>,
}

impl CulpertLayer {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }
}

impl<S> Layer<S> for CulpertLayer
where
    S: ::tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let _reentry = crate::sampler::enter_reentry_zone();
        let Some(span_id): Option<SpanId> = NonZeroU64::new(id.into_u64()) else {
            return;
        };

        let name = attrs.metadata().name().to_string();

        let parent: Option<SpanId> = attrs
            .parent()
            .and_then(|p| NonZeroU64::new(p.into_u64()))
            .or_else(|| {
                ctx.lookup_current()
                    .and_then(|cur| NonZeroU64::new(cur.id().into_u64()))
            });

        let mut by_id = self.shared.metadata.write();
        by_id.insert(
            span_id,
            TracingSpanEntry {
                meta: SpanMetadata { name, parent },
                closed: false,
            },
        );
    }

    fn on_close(&self, id: Id, _ctx: Context<'_, S>) {
        let _reentry = crate::sampler::enter_reentry_zone();
        let Some(span_id): Option<SpanId> = NonZeroU64::new(id.into_u64()) else {
            return;
        };
        if let Some(entry) = self.shared.metadata.write().get_mut(&span_id) {
            entry.closed = true;
        }
    }
}
