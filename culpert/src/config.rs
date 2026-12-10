//! Profiler configuration.

use std::collections::HashMap;

/// How [`TrackingAllocator`](crate::TrackingAllocator) walks the call
/// stack on each sampled allocation.
///
/// See [`crate::stack_capture`] for the underlying mechanics. tl;dr:
/// `Backtrace` is portable and exact at the cost of ~100 ns–several µs
/// per frame; `FramePointer` is ~5–10 ns per frame on x86_64 / aarch64
/// builds compiled with `-C force-frame-pointers=yes` (and falls back
/// to `Backtrace` elsewhere).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StackCaptureStrategy {
    /// Use the [`backtrace`] crate, which consults the compiler-emitted
    /// Call Frame Information tables to unwind. Works on every
    /// supported platform regardless of build flags. **This is the default.**
    #[default]
    Backtrace,

    /// Walk the frame-pointer linked list directly: two memory loads
    /// per frame, no metadata table lookup. Requires the program (and
    /// any dependencies whose frames you want to see) to have been
    /// compiled with `RUSTFLAGS="-C force-frame-pointers=yes"` —
    /// otherwise the walk terminates at the first frame-pointer-less
    /// function and you get a shallow stack.
    ///
    /// Implemented on Linux, Android, macOS, and iOS for `target_arch =
    /// "x86_64"` and `target_arch = "aarch64"`. Other targets silently
    /// fall back to [`Backtrace`](Self::Backtrace) when Culpert cannot get
    /// authoritative bounds for the calling thread's stack.
    FramePointer,
}

/// Configuration for the [installed profiler](crate::install).
#[derive(Clone, Debug)]
pub struct Config {
    /// Mean bytes between samples. Higher = lower overhead, coarser signal.
    /// Default 512 KiB, matching jemalloc's heap profiler.
    ///
    /// Set to `0` for **exact mode**: every allocation is recorded with zero
    /// Monte-Carlo sampling variance (ideal for deterministic CI benchmarks;
    /// pair with [`StackCaptureStrategy::FramePointer`] and a generous
    /// [`buffer_capacity`](Self::buffer_capacity)).
    pub rate_bytes: u64,

    /// Maximum number of stack frames captured per sample. Frames beyond
    /// this depth are dropped.
    pub stack_depth: usize,

    /// Per-thread sample buffer capacity. When full, additional samples on
    /// that thread are dropped and counted via
    /// [`Profile::dropped_samples`](crate::Profile::dropped_samples).
    pub buffer_capacity: usize,

    /// How to walk the stack on each sample. See [`StackCaptureStrategy`]
    /// for trade-offs. Default [`Backtrace`](StackCaptureStrategy::Backtrace).
    pub stack_capture_strategy: StackCaptureStrategy,

    /// Arbitrary key/value pairs to embed in every exported profile.
    ///
    /// Written verbatim into the pprof file's `comment` field (one entry
    /// per `key=value` line, see the pprof spec). Read back by
    /// `culpert::pprof::metadata()` and surfaced by `culpert info`.
    ///
    /// Intended for build / git / CI annotations so a profile is
    /// self-describing on the wire — typical entries:
    ///
    /// ```rust
    /// # use culpert::Config;
    /// # let _ =
    /// Config {
    ///     metadata: [
    ///         ("commit_sha", env!("CARGO_PKG_VERSION")),
    ///         ("service",    "edge-worker"),
    ///         ("branch",     "main"),
    ///     ]
    ///     .into_iter()
    ///     .map(|(k, v)| (k.to_string(), v.to_string()))
    ///     .collect(),
    ///     ..Default::default()
    /// }
    /// # ;
    /// ```
    ///
    /// Default is empty. Keys must not contain `=` or start with `culpert.`
    /// (reserved for internal diagnostics). Values are arbitrary.
    pub metadata: HashMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            rate_bytes: 1 << 19, // 512 KiB
            stack_depth: 32,
            buffer_capacity: 1024,
            stack_capture_strategy: StackCaptureStrategy::Backtrace,
            metadata: HashMap::new(),
        }
    }
}

impl Config {
    /// Preset for **exact, zero-noise** allocation profiling (`rate_bytes = 0`),
    /// using [`StackCaptureStrategy::FramePointer`] and a 262,144-sample
    /// per-thread buffer.
    ///
    /// Ideal for deterministic CI benchmarks (e.g. compiler / rule-engine
    /// corpora) where eliminating sampling variance makes even small
    /// allocation regressions unambiguous.
    pub fn exact() -> Self {
        Self {
            rate_bytes: 0,
            stack_depth: 32,
            buffer_capacity: 262_144,
            stack_capture_strategy: StackCaptureStrategy::FramePointer,
            metadata: HashMap::new(),
        }
    }

    /// Build a [`Config`] starting from [`Config::default()`] and applying
    /// environment overrides if set:
    ///
    /// - `CULPERT_RATE_BYTES` — sampling interval in bytes (`0` for exact mode)
    /// - `CULPERT_STACK_DEPTH` — max stack frames per sample
    /// - `CULPERT_BUFFER_CAPACITY` — per-thread sample buffer capacity
    /// - `CULPERT_STACK_CAPTURE` — `"fp"` / `"frame_pointer"` or `"backtrace"`
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("CULPERT_RATE_BYTES") {
            if let Ok(n) = v.trim().parse::<u64>() {
                cfg.rate_bytes = n;
            }
        }
        if let Ok(v) = std::env::var("CULPERT_STACK_DEPTH") {
            if let Ok(n) = v.trim().parse::<usize>() {
                cfg.stack_depth = n;
            }
        }
        if let Ok(v) = std::env::var("CULPERT_BUFFER_CAPACITY") {
            if let Ok(n) = v.trim().parse::<usize>() {
                cfg.buffer_capacity = n;
            }
        }
        if let Ok(v) = std::env::var("CULPERT_STACK_CAPTURE") {
            match v.trim().to_ascii_lowercase().as_str() {
                "fp" | "frame_pointer" | "frame-pointer" | "framepointer" => {
                    cfg.stack_capture_strategy = StackCaptureStrategy::FramePointer;
                }
                "bt" | "backtrace" => {
                    cfg.stack_capture_strategy = StackCaptureStrategy::Backtrace;
                }
                _ => {}
            }
        }
        cfg
    }

    /// Set [`Config::rate_bytes`].
    pub fn with_rate_bytes(mut self, rate_bytes: u64) -> Self {
        self.rate_bytes = rate_bytes;
        self
    }

    /// Set [`Config::stack_depth`].
    pub fn with_stack_depth(mut self, stack_depth: usize) -> Self {
        self.stack_depth = stack_depth;
        self
    }

    /// Set [`Config::buffer_capacity`].
    pub fn with_buffer_capacity(mut self, buffer_capacity: usize) -> Self {
        self.buffer_capacity = buffer_capacity;
        self
    }

    /// Set [`Config::stack_capture_strategy`].
    pub fn with_stack_capture(mut self, strategy: StackCaptureStrategy) -> Self {
        self.stack_capture_strategy = strategy;
        self
    }

    /// Insert one metadata key/value pair into [`Config::metadata`].
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Auto-populate common CI metadata (`commit_sha`, `branch`, `ci_job_url`,
    /// `ci_pipeline_id`) from standard GitLab CI and GitHub Actions environment
    /// variables when present, without overwriting keys already set.
    pub fn with_ci_metadata(mut self) -> Self {
        let sha = std::env::var("CI_COMMIT_SHA")
            .ok()
            .or_else(|| std::env::var("GITHUB_SHA").ok());
        if let Some(sha) = sha.filter(|s| !s.is_empty()) {
            self.metadata.entry("commit_sha".to_string()).or_insert(sha);
        }

        let branch = std::env::var("CI_COMMIT_BRANCH")
            .ok()
            .or_else(|| std::env::var("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME").ok())
            .or_else(|| std::env::var("GITHUB_HEAD_REF").ok())
            .or_else(|| std::env::var("GITHUB_REF_NAME").ok());
        if let Some(branch) = branch.filter(|s| !s.is_empty()) {
            self.metadata.entry("branch".to_string()).or_insert(branch);
        }

        if let Ok(job_url) = std::env::var("CI_JOB_URL") {
            if !job_url.is_empty() {
                self.metadata
                    .entry("ci_job_url".to_string())
                    .or_insert(job_url);
            }
        }
        self
    }
}
