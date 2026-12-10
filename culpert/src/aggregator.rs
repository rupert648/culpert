//! Snapshot path: drain per-thread sample buffers, bucket by `(span, frames)`,
//! resolve symbols (with per-snapshot IP caching), and return a [`Profile`].

use crate::config::Config;
use crate::sample::RawSample;
use crate::span::{SpanContext, SpanId, SpanMetadata};
use crate::stack_capture::Frames;
use crate::thread_state;
use std::collections::HashMap;
use std::path::Path;

/// One resolved stack frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Instruction pointer.
    pub ip: usize,
    /// Demangled symbol name, if resolved.
    pub name: Option<String>,
    /// Source file path, if available.
    pub filename: Option<String>,
    /// Source line number, if available.
    pub lineno: Option<u32>,
}

/// One aggregated bucket of allocation samples sharing the same span and
/// callsite.
#[derive(Clone, Debug)]
pub struct ProfileEntry {
    /// Span attribution. `None` for samples taken outside any span scope.
    pub span: Option<SpanId>,
    /// Resolved callsite, top-of-stack first.
    pub frames: Vec<Frame>,
    /// Bernstein-weighted, **unbiased** estimate of total bytes allocated
    /// in this `(span, callsite)` bucket.
    ///
    /// Each underlying sample contributes `bytes / (1 − exp(−bytes/rate_bytes))`,
    /// the inverse of the per-alloc sampling probability. Across many
    /// samples this sum converges to the true total bytes allocated;
    /// for individual buckets the Monte-Carlo standard error scales as
    /// `~sqrt(rate_bytes × bytes_total)`.
    ///
    /// When `Config::rate_bytes == 0` (exact mode), this equals the exact
    /// sum of allocated bytes with zero sampling variance.
    pub bytes_total: u64,
    /// Number of samples in this bucket.
    pub samples: u64,
}

/// A snapshot of accumulated allocation samples since the last snapshot.
///
/// Note: snapshots are *destructive* — taking a snapshot drains every
/// thread's per-thread sample buffer and resets the per-window counters.
#[derive(Clone, Debug, Default)]
pub struct Profile {
    /// One entry per unique `(span, callsite)` pair.
    pub entries: Vec<ProfileEntry>,
    /// Metadata for every span ID referenced by `entries` (plus transitive
    /// parents).
    pub spans: HashMap<SpanId, SpanMetadata>,
    /// Total samples dropped due to per-thread buffer overflow.
    /// A non-zero value means the profile under-counts allocations
    /// proportionally on the affected threads — increase
    /// [`Config::buffer_capacity`] or snapshot more frequently.
    pub dropped_samples: u64,
    /// Elapsed wall-clock duration of this snapshot window in nanoseconds.
    pub duration_nanos: u64,
    /// Exact process-wide bytes allocated across all tracked threads during
    /// this window (zero sampling noise).
    pub exact_alloc_bytes: u64,
    /// Exact process-wide allocation operations across all tracked threads.
    pub exact_alloc_count: u64,
    /// Exact process-wide bytes deallocated across all tracked threads during
    /// this window.
    pub exact_dealloc_bytes: u64,
    /// Exact process-wide deallocation operations across all tracked threads.
    pub exact_dealloc_count: u64,
    /// Copy of the config the profile was taken with, for downstream tools.
    pub config: Config,
}

impl Profile {
    /// Total estimated bytes across all [`entries`](Self::entries).
    pub fn total_bytes(&self) -> u64 {
        self.entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.bytes_total))
    }

    /// Total recorded samples across all [`entries`](Self::entries).
    pub fn total_samples(&self) -> u64 {
        self.entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.samples))
    }

    /// Exact net retained bytes (`exact_alloc_bytes - exact_dealloc_bytes`)
    /// observed during this snapshot window. Positive values indicate net
    /// heap growth (or potential leaks) over the window.
    pub fn net_retained_bytes(&self) -> i128 {
        self.exact_alloc_bytes as i128 - self.exact_dealloc_bytes as i128
    }

    /// Encode this profile as raw pprof protobuf bytes.
    pub fn encode_pprof(&self) -> Vec<u8> {
        crate::pprof::encode(self)
    }

    /// Encode this profile as gzip-compressed pprof bytes (`*.pb.gz`).
    pub fn encode_pprof_gzipped(&self) -> std::io::Result<Vec<u8>> {
        crate::pprof::encode_gzipped(self)
    }

    /// Encode and write this profile as a gzip-compressed `.pb.gz` file at
    /// `path`, creating parent directories automatically. Returns the number
    /// of compressed bytes written.
    pub fn write_pprof_gzipped(&self, path: impl AsRef<Path>) -> std::io::Result<usize> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = self.encode_pprof_gzipped()?;
        std::fs::write(path, &bytes)?;
        Ok(bytes.len())
    }
}

pub(crate) fn snapshot(config: &Config, ctx: &dyn SpanContext, duration_nanos: u64) -> Profile {
    crate::debug::dbglog!("aggregator::snapshot: starting drain");

    // Drain every live thread + deceased threads.
    let mut raw: Vec<RawSample> = Vec::new();
    let (dropped_samples, exact) = thread_state::drain_all(&mut raw);

    crate::debug::dbglog!(
        "aggregator::snapshot: drain done, {} raw samples",
        raw.len()
    );

    // Bucket by exact (span, frames) so distinct callsites can never collide.
    // Each sample contributes its Bernstein-corrected weight.
    let mut buckets: HashMap<(Option<SpanId>, Frames), Bucket> = HashMap::new();
    for s in raw {
        let entry = buckets.entry((s.span, s.frames)).or_insert(Bucket {
            bytes_total: 0,
            samples: 0,
        });
        entry.bytes_total = entry
            .bytes_total
            .saturating_add(bernstein_weight(s.bytes, config.rate_bytes));
        entry.samples = entry.samples.saturating_add(1);
    }

    crate::debug::dbglog!(
        "aggregator::snapshot: {} buckets, resolving symbols",
        buckets.len()
    );

    // Cache symbol resolution per unique instruction pointer across all
    // buckets — services commonly have thousands of buckets sharing a few
    // hundred distinct IPs, making this 10x–100x faster than resolving per
    // bucket.
    let mut ip_cache: HashMap<usize, Frame> = HashMap::new();
    let entries: Vec<ProfileEntry> = buckets
        .into_iter()
        .map(|((span, frames), b)| ProfileEntry {
            span,
            frames: resolve_frames(&frames, &mut ip_cache),
            bytes_total: b.bytes_total,
            samples: b.samples,
        })
        .collect();

    crate::debug::dbglog!(
        "aggregator::snapshot: resolved {} unique IPs, looking up span metadata",
        ip_cache.len()
    );

    // Seed the spans map with metadata for every span referenced by a
    // sample, then walk parent chains transitively so the report can
    // build a complete tree even when a parent span had no allocations
    // of its own (and therefore no direct samples).
    let mut spans: HashMap<SpanId, SpanMetadata> = HashMap::new();
    let mut frontier: Vec<SpanId> = Vec::new();
    for entry in &entries {
        if let Some(id) = entry.span {
            spans.entry(id).or_insert_with(|| {
                let meta = ctx.metadata(id).unwrap_or_else(|| SpanMetadata {
                    name: format!("<unknown:{}>", id.get()),
                    parent: None,
                });
                if let Some(parent) = meta.parent {
                    frontier.push(parent);
                }
                meta
            });
        }
    }
    while let Some(parent_id) = frontier.pop() {
        spans.entry(parent_id).or_insert_with(|| {
            let meta = ctx.metadata(parent_id).unwrap_or_else(|| SpanMetadata {
                name: format!("<unknown:{}>", parent_id.get()),
                parent: None,
            });
            if let Some(grandparent) = meta.parent {
                frontier.push(grandparent);
            }
            meta
        });
    }

    // Let the SpanContext evict its internal metadata cache now that we've
    // copied everything we need into `spans`.
    ctx.on_snapshot();

    crate::debug::dbglog!("aggregator::snapshot: done");

    Profile {
        entries,
        spans,
        dropped_samples,
        duration_nanos,
        exact_alloc_bytes: exact.alloc_bytes,
        exact_alloc_count: exact.alloc_count,
        exact_dealloc_bytes: exact.dealloc_bytes,
        exact_dealloc_count: exact.dealloc_count,
        config: config.clone(),
    }
}

struct Bucket {
    bytes_total: u64,
    samples: u64,
}

/// Bernstein correction for geometric sampling.
///
/// Under geometric sampling, an allocation of `bytes` bytes is observed with
/// probability `p = 1 − exp(−bytes/rate)` (the chance that at least one
/// sample point falls within the alloc). Weighting each observed sample by
/// `1/p` yields an unbiased estimator of total bytes allocated:
///
/// ```text
/// E[weight | sampled] · P(sampled) = bytes/p · p = bytes
/// ```
///
/// For `bytes >> rate` (alloc guaranteed sampled) this reduces to `bytes`.
/// For `bytes << rate` it inflates to ~`rate`, statistically representing
/// the many similar small allocs that *weren't* sampled.
///
/// `rate == 0` falls back to raw bytes (exact mode, no correction needed).
fn bernstein_weight(bytes: u64, rate: u64) -> u64 {
    if rate == 0 {
        return bytes;
    }
    let b = bytes as f64;
    let r = rate as f64;
    let p_sampled = 1.0 - (-b / r).exp();
    (b / p_sampled.max(f64::EPSILON)) as u64
}

fn resolve_frames(ips: &[usize], cache: &mut HashMap<usize, Frame>) -> Vec<Frame> {
    ips.iter()
        .map(|&ip| {
            cache
                .entry(ip)
                .or_insert_with(|| resolve_one_ip(ip))
                .clone()
        })
        .collect()
}

fn resolve_one_ip(ip: usize) -> Frame {
    let mut name: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut lineno: Option<u32> = None;
    // SAFETY: backtrace::resolve takes a *mut c_void which it does not
    // dereference; it consults debug info. The cast is safe.
    backtrace::resolve(ip as *mut _, |sym| {
        if name.is_none() {
            name = sym.name().map(|n| n.to_string());
        }
        if filename.is_none() {
            filename = sym.filename().map(|p| p.to_string_lossy().into_owned());
        }
        if lineno.is_none() {
            lineno = sym.lineno();
        }
    });
    Frame {
        ip,
        name,
        filename,
        lineno,
    }
}
