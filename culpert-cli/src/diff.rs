//! `culpert diff` — statistical, policy-aware, callsite-drilling CI regression
//! engine.
//!
//! Features:
//! - Single or multi-baseline comparison (median + MAD empirical jitter across
//!   historical baseline runs)
//! - Horvitz-Thompson sampling variance & z-score signal gating (`--min-z`)
//! - Cross-rate comparison (warns rather than crashing when `rate_bytes` changes)
//! - Policy file support (`--policy culpert.toml`) with glob ignores, per-span
//!   overrides, and hard absolute budgets (`max_bytes`, `max_total_bytes`)
//! - Automatic callsite culprit drill-down for regressed / new / over-budget spans
//! - Cycle-safe tree diffing (`--tree`) with unknown-parent grouping
//! - Multi-output single pass (`--write-json`, `--write-markdown`) and UTF-8-safe
//!   middle truncation (`--max-span-name-len`)

use crate::bytes::{format_bytes, format_rate, format_signed_bytes, truncate_middle};
use crate::policy::{Policy, ResolvedSpanRule};
use crate::profile::{
    aggregate_by_span, aggregate_callsites, extract_span_pairs, load_profile, profile_rate_bytes,
    CallsiteFilter, PairAcc, SpanRow,
};
use crate::stats::{diff_standard_error, summarize_baseline, z_score, BaselineEstimate};
use culpert::pprof::{self, proto, ProfileDiagnostics};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum DiffFormat {
    Text,
    Markdown,
    Json,
}

/// Inputs to [`run_diff`].
pub struct DiffOptions {
    pub baseline_paths: Vec<PathBuf>,
    pub after_path: PathBuf,
    pub top: usize,
    pub threshold_bytes: u64,
    pub threshold_bytes_explicit: bool,
    pub threshold_pct: f64,
    pub threshold_pct_explicit: bool,
    pub min_span_bytes: u64,
    pub min_span_bytes_explicit: bool,
    pub min_z: f64,
    pub min_z_explicit: bool,
    pub min_profile_bytes: u64,
    pub min_profile_bytes_explicit: bool,
    pub max_span_name_len: usize,
    pub callsites: usize,
    pub ignore_patterns: Vec<String>,
    pub policy_path: Option<PathBuf>,
    pub format: DiffFormat,
    pub tree: bool,
    pub write_json: Option<PathBuf>,
    pub write_markdown: Option<PathBuf>,
}

/// Callsite delta inside a regressed/new/over-budget span.
#[derive(Clone, Debug)]
struct CallsiteDelta {
    label: String,
    before: u64,
    after: u64,
    delta: i128,
}

/// Per-span delta entry for the diff report.
struct DiffRow {
    name: String,
    before: u64,
    after: u64,
    delta: i128,
    pct: Option<f64>,
    se_bytes: f64,
    z_score: Option<f64>,
    max_bytes: Option<u64>,
    kind: DiffKind,
    callsites: Vec<CallsiteDelta>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    /// Span exceeded a hard `max_bytes` policy budget.
    BudgetExceeded,
    /// Span grew past all active gates (bytes, pct, min_span_bytes, min_z).
    Regression,
    /// Span shrank past all active gates.
    Improvement,
    /// Span appeared in `after` but not in baseline(s) and exceeded threshold.
    New,
    /// Span was in baseline(s) but absent in `after` and exceeded threshold.
    Gone,
    /// Change suppressed by thresholds or statistical noise gate.
    Quiet,
    /// Span explicitly ignored via `--ignore` or policy `ignore`.
    Ignored,
}

impl DiffKind {
    fn is_failing(self, fail_on_new: bool) -> bool {
        match self {
            DiffKind::BudgetExceeded | DiffKind::Regression => true,
            DiffKind::New => fail_on_new,
            _ => false,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            DiffKind::BudgetExceeded => "budget_exceeded",
            DiffKind::Regression => "regression",
            DiffKind::Improvement => "improvement",
            DiffKind::New => "new",
            DiffKind::Gone => "gone",
            DiffKind::Quiet => "quiet",
            DiffKind::Ignored => "ignored",
        }
    }
}

struct DiffThresholds {
    bytes: u64,
    pct: f64,
    min_span_bytes: u64,
    min_z: f64,
    min_profile_bytes: u64,
    max_total_bytes: Option<u64>,
    fail_on_new: bool,
}

struct DiffSummary<'a> {
    baseline_paths: &'a [PathBuf],
    after_path: &'a PathBuf,
    before_total: u64,
    after_total: u64,
    before_rate_bytes: u64,
    after_rate_bytes: u64,
    before_diag: ProfileDiagnostics,
    after_diag: ProfileDiagnostics,
    thresholds: DiffThresholds,
    quiet_count: usize,
    ignored_count: usize,
    max_span_name_len: usize,
    total_budget_exceeded: bool,
}

/// Run the diff command. Returns `Ok(true)` if any failing finding occurred
/// (regression, over-budget span/total, or NEW span when `fail_on_new` is true).
pub fn run_diff(opts: DiffOptions) -> Result<bool, Box<dyn std::error::Error>> {
    if opts.baseline_paths.is_empty() {
        return Err("at least one baseline profile is required".into());
    }

    let policy = match &opts.policy_path {
        Some(p) => Policy::load(p)?,
        None => Policy::default(),
    };

    let thresholds = DiffThresholds {
        bytes: if opts.threshold_bytes_explicit {
            opts.threshold_bytes
        } else {
            policy
                .defaults
                .threshold_bytes
                .unwrap_or(opts.threshold_bytes)
        },
        pct: if opts.threshold_pct_explicit {
            opts.threshold_pct
        } else {
            policy.defaults.threshold_pct.unwrap_or(opts.threshold_pct)
        },
        min_span_bytes: if opts.min_span_bytes_explicit {
            opts.min_span_bytes
        } else {
            policy
                .defaults
                .min_span_bytes
                .unwrap_or(opts.min_span_bytes)
        },
        min_z: if opts.min_z_explicit {
            opts.min_z
        } else {
            policy.defaults.min_z.unwrap_or(opts.min_z)
        },
        min_profile_bytes: if opts.min_profile_bytes_explicit {
            opts.min_profile_bytes
        } else {
            policy
                .defaults
                .min_profile_bytes
                .unwrap_or(opts.min_profile_bytes)
        },
        max_total_bytes: policy.defaults.max_total_bytes,
        fail_on_new: policy.defaults.fail_on_new.unwrap_or(true),
    };

    let mut baseline_profiles = Vec::with_capacity(opts.baseline_paths.len());
    for p in &opts.baseline_paths {
        baseline_profiles.push(load_profile(p)?);
    }
    let after_profile = load_profile(&opts.after_path)?;

    let before_rate_bytes = profile_rate_bytes(&baseline_profiles[0]);
    let after_rate_bytes = profile_rate_bytes(&after_profile);
    if baseline_profiles
        .iter()
        .any(|p| profile_rate_bytes(p) != after_rate_bytes)
    {
        eprintln!(
            "warning: sample rates differ (baseline={}, after={}); comparing Bernstein-unbiased \
             estimates with per-profile sampling variance.",
            format_rate(before_rate_bytes),
            format_rate(after_rate_bytes),
        );
    }

    let before_diag = pprof::diagnostics(&baseline_profiles[0]);
    let after_diag = pprof::diagnostics(&after_profile);

    // Aggregate every baseline profile by span name.
    let baseline_maps: Vec<(HashMap<String, SpanRow>, u64)> = baseline_profiles
        .iter()
        .map(|p| {
            let rows = aggregate_by_span(p);
            let map: HashMap<String, SpanRow> =
                rows.into_iter().map(|r| (r.name.clone(), r)).collect();
            (map, profile_rate_bytes(p))
        })
        .collect();

    let after_rows = aggregate_by_span(&after_profile);
    let after_total: u64 = after_rows.iter().map(|r| r.bytes_total).sum();

    if thresholds.min_profile_bytes > 0 && after_total < thresholds.min_profile_bytes {
        return Err(format!(
            "candidate profile total {} is below min_profile_bytes {}; capture is likely incomplete or broken",
            format_bytes(after_total),
            format_bytes(thresholds.min_profile_bytes),
        )
        .into());
    }

    let after_by_name: HashMap<String, SpanRow> = after_rows
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();

    // Baseline total: median of individual baseline totals.
    let mut baseline_totals: Vec<u64> = baseline_maps
        .iter()
        .map(|(m, _)| m.values().map(|r| r.bytes_total).sum())
        .collect();
    baseline_totals.sort_unstable();
    let before_total = if baseline_totals.len().is_multiple_of(2) {
        let mid = baseline_totals.len() / 2;
        ((baseline_totals[mid - 1] as u128 + baseline_totals[mid] as u128) / 2) as u64
    } else {
        baseline_totals[baseline_totals.len() / 2]
    };

    // Union of all span names across all baselines and after.
    let mut all_names: Vec<String> = baseline_maps
        .iter()
        .flat_map(|(m, _)| m.keys().cloned())
        .chain(after_by_name.keys().cloned())
        .collect();
    all_names.sort();
    all_names.dedup();

    let base_rule = ResolvedSpanRule {
        threshold_bytes: thresholds.bytes,
        threshold_pct: thresholds.pct,
        min_span_bytes: thresholds.min_span_bytes,
        min_z: thresholds.min_z,
        max_bytes: None,
        fail_on_new: thresholds.fail_on_new,
        ignored: false,
    };

    let mut diffs: Vec<DiffRow> = all_names
        .into_iter()
        .map(|name| {
            let obs: Vec<(u64, f64, u64)> = baseline_maps
                .iter()
                .map(|(m, rate)| {
                    m.get(&name)
                        .map(|r| (r.bytes_total, r.variance, *rate))
                        .unwrap_or((0, 0.0, *rate))
                })
                .collect();
            let base_est: BaselineEstimate = summarize_baseline(&obs);
            let before = base_est.bytes;

            let (after, after_var) = after_by_name
                .get(&name)
                .map(|r| (r.bytes_total, r.variance))
                .unwrap_or((0, 0.0));

            let delta = after as i128 - before as i128;
            let pct = if before == 0 {
                None
            } else {
                Some(100.0 * delta as f64 / before as f64)
            };
            let se_bytes = diff_standard_error(base_est, after, after_var, after_rate_bytes);
            let z = z_score(delta, se_bytes);

            let rule = policy.resolve(&name, base_rule, &opts.ignore_patterns);
            let kind = classify(before, after, delta, pct, z, &rule);

            DiffRow {
                name,
                before,
                after,
                delta,
                pct,
                se_bytes,
                z_score: z,
                max_bytes: rule.max_bytes,
                kind,
                callsites: Vec::new(),
            }
        })
        .collect();

    // Sort by |delta| descending (ties broken by name for deterministic output).
    diffs.sort_by(|a, b| {
        b.delta
            .unsigned_abs()
            .cmp(&a.delta.unsigned_abs())
            .then_with(|| a.name.cmp(&b.name))
    });

    // Drill into callsites for every failing/regressed/new/budget-exceeded span
    // up to `--top` so engineers immediately see WHICH function/line regressed.
    if opts.callsites > 0 {
        let mut drilled = 0usize;
        for row in &mut diffs {
            if matches!(
                row.kind,
                DiffKind::BudgetExceeded | DiffKind::Regression | DiffKind::New
            ) && drilled < opts.top
            {
                row.callsites = diff_span_callsites(
                    &baseline_profiles,
                    &after_profile,
                    &row.name,
                    opts.callsites,
                );
                drilled += 1;
            }
        }
    }

    let budget_exceeded: Vec<&DiffRow> = diffs
        .iter()
        .filter(|d| d.kind == DiffKind::BudgetExceeded)
        .take(opts.top)
        .collect();
    let regressions: Vec<&DiffRow> = diffs
        .iter()
        .filter(|d| matches!(d.kind, DiffKind::Regression | DiffKind::New))
        .take(opts.top)
        .collect();
    let improvements: Vec<&DiffRow> = diffs
        .iter()
        .filter(|d| matches!(d.kind, DiffKind::Improvement | DiffKind::Gone))
        .take(opts.top)
        .collect();
    let quiet_count = diffs.iter().filter(|d| d.kind == DiffKind::Quiet).count();
    let ignored_count = diffs.iter().filter(|d| d.kind == DiffKind::Ignored).count();

    let total_budget_exceeded = thresholds
        .max_total_bytes
        .is_some_and(|cap| after_total > cap);

    let had_regressions = total_budget_exceeded
        || diffs.iter().any(|d| {
            let rule = policy.resolve(&d.name, base_rule, &opts.ignore_patterns);
            d.kind.is_failing(rule.fail_on_new)
        });

    let summary = DiffSummary {
        baseline_paths: &opts.baseline_paths,
        after_path: &opts.after_path,
        before_total,
        after_total,
        before_rate_bytes,
        after_rate_bytes,
        before_diag,
        after_diag,
        thresholds,
        quiet_count,
        ignored_count,
        max_span_name_len: opts.max_span_name_len,
        total_budget_exceeded,
    };

    // Build tree lazily if needed by stdout or `--write-markdown`.
    let tree_roots = if opts.tree {
        Some(build_diff_tree(
            &baseline_profiles,
            &after_profile,
            &policy,
            base_rule,
            &opts.ignore_patterns,
        ))
    } else {
        None
    };

    let render_md = || -> String {
        if let Some(roots) = &tree_roots {
            render_diff_tree_markdown(&summary, roots, opts.top)
        } else {
            render_diff_markdown(&summary, &budget_exceeded, &regressions, &improvements)
        }
    };

    let render_json_str = || -> Result<String, Box<dyn std::error::Error>> {
        render_diff_json(
            &summary,
            &diffs,
            &baseline_profiles[0],
            &after_profile,
            had_regressions,
        )
    };

    // Primary output to stdout.
    match opts.format {
        DiffFormat::Text => {
            let text = if let Some(roots) = &tree_roots {
                render_diff_tree_text(&summary, roots, opts.top)
            } else {
                render_diff_text(&summary, &budget_exceeded, &regressions, &improvements)
            };
            print!("{text}");
        }
        DiffFormat::Markdown => {
            print!("{}", render_md());
        }
        DiffFormat::Json => {
            println!("{}", render_json_str()?);
        }
    }

    // Optional sidecar outputs so CI doesn't have to run `culpert diff` 3x.
    if let Some(json_path) = &opts.write_json {
        if let Some(parent) = json_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(json_path, format!("{}\n", render_json_str()?))?;
    }
    if let Some(md_path) = &opts.write_markdown {
        if let Some(parent) = md_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(md_path, render_md())?;
    }

    Ok(had_regressions)
}

fn classify(
    before: u64,
    after: u64,
    delta: i128,
    pct: Option<f64>,
    z: Option<f64>,
    rule: &ResolvedSpanRule,
) -> DiffKind {
    if rule.ignored {
        return DiffKind::Ignored;
    }
    if let Some(cap) = rule.max_bytes {
        if after > cap {
            return DiffKind::BudgetExceeded;
        }
    }
    if before.max(after) < rule.min_span_bytes {
        return DiffKind::Quiet;
    }

    // Statistical significance gate: if `min_z > 0`, require |z| >= min_z
    // (exact-mode `z == None` means infinite significance and always passes).
    let passes_z = rule.min_z <= 0.0 || z.is_none_or(|zv| zv.abs() >= rule.min_z);
    if !passes_z {
        return DiffKind::Quiet;
    }

    if before == 0 && after > 0 {
        return if after >= rule.threshold_bytes {
            DiffKind::New
        } else {
            DiffKind::Quiet
        };
    }
    if before > 0 && after == 0 {
        return if before >= rule.threshold_bytes {
            DiffKind::Gone
        } else {
            DiffKind::Quiet
        };
    }

    let abs_bytes = delta.unsigned_abs();
    let passes_bytes = abs_bytes >= rule.threshold_bytes as u128;
    let passes_pct = pct.is_some_and(|p| p.abs() >= rule.threshold_pct);
    if !(passes_bytes && passes_pct) {
        return DiffKind::Quiet;
    }
    if delta > 0 {
        DiffKind::Regression
    } else {
        DiffKind::Improvement
    }
}

/// Diff leaf callsites within `span_name` between baseline(s) and `after`,
/// returning the top `limit` callsites sorted by positive delta descending.
fn diff_span_callsites(
    baselines: &[proto::Profile],
    after: &proto::Profile,
    span_name: &str,
    limit: usize,
) -> Vec<CallsiteDelta> {
    let filter = if span_name == "(no span)" {
        CallsiteFilter::NoSpan
    } else {
        CallsiteFilter::WithSpan(span_name.to_string())
    };

    let mut before_by_label: HashMap<String, Vec<u64>> = HashMap::new();
    let n = baselines.len();
    for (idx, p) in baselines.iter().enumerate() {
        for row in aggregate_callsites(p, &filter) {
            let entry = before_by_label
                .entry(row.label)
                .or_insert_with(|| vec![0; n]);
            entry[idx] = entry[idx].saturating_add(row.bytes_total);
        }
    }

    let after_by_label: HashMap<String, u64> = aggregate_callsites(after, &filter)
        .into_iter()
        .map(|r| (r.label, r.bytes_total))
        .collect();

    let mut labels: Vec<String> = before_by_label
        .keys()
        .chain(after_by_label.keys())
        .cloned()
        .collect();
    labels.sort();
    labels.dedup();

    let mut deltas: Vec<CallsiteDelta> = labels
        .into_iter()
        .filter_map(|label| {
            let before = before_by_label
                .get(&label)
                .map(|vals| {
                    let mut sorted = vals.clone();
                    sorted.sort_unstable();
                    if sorted.len().is_multiple_of(2) {
                        let m = sorted.len() / 2;
                        ((sorted[m - 1] as u128 + sorted[m] as u128) / 2) as u64
                    } else {
                        sorted[sorted.len() / 2]
                    }
                })
                .unwrap_or(0);
            let after_b = after_by_label.get(&label).copied().unwrap_or(0);
            let delta = after_b as i128 - before as i128;
            if delta <= 0 {
                return None;
            }
            Some(CallsiteDelta {
                label,
                before,
                after: after_b,
                delta,
            })
        })
        .collect();

    deltas.sort_by(|a, b| b.delta.cmp(&a.delta).then_with(|| a.label.cmp(&b.label)));
    deltas.truncate(limit);
    deltas
}

fn format_signal_text(se_bytes: f64, z: Option<f64>) -> String {
    match z {
        None => "exact".to_string(),
        Some(_) if se_bytes <= 0.0 => "exact".to_string(),
        Some(zv) => format!("{:.1}σ", zv.abs()),
    }
}

fn format_signal_markdown(se_bytes: f64, z: Option<f64>, is_regression: bool) -> String {
    match z {
        None => "exact".to_string(),
        Some(_) if se_bytes <= 0.0 => "exact".to_string(),
        Some(zv) => {
            let az = zv.abs();
            if is_regression {
                if az >= 3.0 {
                    format!("🔴 {az:.1}σ")
                } else if az >= 2.0 {
                    format!("🟠 {az:.1}σ")
                } else {
                    format!("⚪ {az:.1}σ")
                }
            } else if az >= 2.0 {
                format!("🟢 {az:.1}σ")
            } else {
                format!("⚪ {az:.1}σ")
            }
        }
    }
}

// ---- text renderer -----------------------------------------------------

fn render_diff_text(
    summary: &DiffSummary,
    budget_exceeded: &[&DiffRow],
    regressions: &[&DiffRow],
    improvements: &[&DiffRow],
) -> String {
    let mut out = String::new();
    let total_delta = summary.after_total as i128 - summary.before_total as i128;
    let total_pct = if summary.before_total == 0 {
        0.0
    } else {
        100.0 * total_delta as f64 / summary.before_total as f64
    };
    let estimate_tag = if summary.after_rate_bytes == 0 {
        "exact"
    } else {
        "estimated"
    };

    let _ = writeln!(out, "Allocation diff:");
    if summary.baseline_paths.len() == 1 {
        let _ = writeln!(out, "  before:  {}", summary.baseline_paths[0].display());
    } else {
        let _ = writeln!(
            out,
            "  before:  {} baselines (median)",
            summary.baseline_paths.len()
        );
    }
    let _ = writeln!(
        out,
        "           total {} ({})",
        format_bytes(summary.before_total),
        if summary.before_rate_bytes == 0 {
            "exact"
        } else {
            "estimated"
        }
    );
    let _ = writeln!(out, "  after:   {}", summary.after_path.display());
    let _ = writeln!(
        out,
        "           total {} ({estimate_tag})  Δ = {}  ({:+.2}%)",
        format_bytes(summary.after_total),
        format_signed_bytes(total_delta),
        total_pct
    );
    if let (Some(b_exact), Some(a_exact)) = (
        summary.before_diag.exact_alloc_bytes,
        summary.after_diag.exact_alloc_bytes,
    ) {
        let edelta = a_exact as i128 - b_exact as i128;
        let _ = writeln!(
            out,
            "  exact:   before {}  after {}  Δ = {}",
            format_bytes(b_exact),
            format_bytes(a_exact),
            format_signed_bytes(edelta),
        );
        if let (Some(b_ret), Some(a_ret)) = (
            summary.before_diag.net_retained_bytes(),
            summary.after_diag.net_retained_bytes(),
        ) {
            let _ = writeln!(
                out,
                "  live Δ:  before {}  after {}  (retained delta {})",
                format_signed_bytes(b_ret),
                format_signed_bytes(a_ret),
                format_signed_bytes(a_ret - b_ret),
            );
        }
    }
    if summary.before_rate_bytes == summary.after_rate_bytes {
        let _ = writeln!(out, "  rate:    {}", format_rate(summary.after_rate_bytes));
    } else {
        let _ = writeln!(
            out,
            "  rate:    before {} / after {}",
            format_rate(summary.before_rate_bytes),
            format_rate(summary.after_rate_bytes),
        );
    }
    let z_clause = if summary.thresholds.min_z > 0.0 {
        format!(" AND |z| ≥ {:.2}σ", summary.thresholds.min_z)
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "  filter:  show changes ≥ {} AND ≥ {:.2}%{z_clause}",
        format_bytes(summary.thresholds.bytes),
        summary.thresholds.pct
    );
    if summary.thresholds.min_span_bytes > 0 {
        let _ = writeln!(
            out,
            "  minimum span total: {} in either profile",
            format_bytes(summary.thresholds.min_span_bytes)
        );
    }
    if summary.before_diag.dropped_samples > 0 || summary.after_diag.dropped_samples > 0 {
        let _ = writeln!(
            out,
            "  WARNING: dropped samples detected (before={}, after={}) — buffer overflow may skew diff!",
            summary.before_diag.dropped_samples, summary.after_diag.dropped_samples
        );
    }
    if summary.total_budget_exceeded {
        if let Some(cap) = summary.thresholds.max_total_bytes {
            let _ = writeln!(
                out,
                "  BUDGET EXCEEDED: total {} exceeds policy max_total_bytes {}",
                format_bytes(summary.after_total),
                format_bytes(cap)
            );
        }
    }
    let _ = writeln!(out);

    if !budget_exceeded.is_empty() {
        write_diff_section_text(
            &mut out,
            "Budget Exceeded",
            budget_exceeded,
            summary.max_span_name_len,
        );
        let _ = writeln!(out);
    }

    write_diff_section_text(
        &mut out,
        "Regressions",
        regressions,
        summary.max_span_name_len,
    );

    // Callsite culprit breakdown for any failing spans.
    let with_callsites: Vec<&DiffRow> = budget_exceeded
        .iter()
        .chain(regressions.iter())
        .copied()
        .filter(|r| !r.callsites.is_empty())
        .collect();
    if !with_callsites.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Top callsite culprits in regressed spans:");
        for row in with_callsites {
            let _ = writeln!(
                out,
                "  {} ({}):",
                truncate_middle(&row.name, summary.max_span_name_len),
                format_signed_bytes(row.delta)
            );
            for cs in &row.callsites {
                let _ = writeln!(
                    out,
                    "    {:>12}  ({} -> {})  {}",
                    format_signed_bytes(cs.delta),
                    format_bytes(cs.before),
                    format_bytes(cs.after),
                    cs.label
                );
            }
        }
    }

    let _ = writeln!(out);
    write_diff_section_text(
        &mut out,
        "Improvements",
        improvements,
        summary.max_span_name_len,
    );

    if summary.quiet_count > 0 || summary.ignored_count > 0 {
        let _ = writeln!(out);
        if summary.quiet_count > 0 {
            let _ = writeln!(
                out,
                "{} span(s) suppressed by thresholds.",
                summary.quiet_count
            );
        }
        if summary.ignored_count > 0 {
            let _ = writeln!(
                out,
                "{} span(s) ignored by policy/flags.",
                summary.ignored_count
            );
        }
    }

    out
}

fn write_diff_section_text(
    out: &mut String,
    title: &str,
    rows: &[&DiffRow],
    max_span_name_len: usize,
) {
    if rows.is_empty() {
        let _ = writeln!(out, "{title}: none");
        return;
    }
    let names: Vec<String> = rows
        .iter()
        .map(|r| truncate_middle(&r.name, max_span_name_len))
        .collect();
    let name_w = names
        .iter()
        .map(|n| n.chars().count())
        .max()
        .unwrap_or(20)
        .max(20);
    let _ = writeln!(out, "{title}:");
    let _ = writeln!(
        out,
        "  {:<name_w$}  {:>12}  {:>12}  {:>12}  {:>8}  {:>8}",
        "span",
        "before",
        "after",
        "Δ",
        "Δ%",
        "signal",
        name_w = name_w
    );
    let _ = writeln!(
        out,
        "  {:-<name_w$}  {:->12}  {:->12}  {:->12}  {:->8}  {:->8}",
        "",
        "",
        "",
        "",
        "",
        "",
        name_w = name_w
    );
    for (d, display_name) in rows.iter().zip(&names) {
        let pct_cell = match (d.kind, d.pct) {
            (DiffKind::BudgetExceeded, _) => {
                if let Some(cap) = d.max_bytes {
                    format!(">{}", format_bytes(cap))
                } else {
                    "BUDGET".to_string()
                }
            }
            (DiffKind::New, _) => "NEW".to_string(),
            (DiffKind::Gone, _) => "GONE".to_string(),
            (_, Some(p)) => format!("{p:+.2}%"),
            (_, None) => "—".to_string(),
        };
        let sig = format_signal_text(d.se_bytes, d.z_score);
        let _ = writeln!(
            out,
            "  {:<name_w$}  {:>12}  {:>12}  {:>12}  {:>8}  {:>8}",
            display_name,
            format_bytes(d.before),
            format_bytes(d.after),
            format_signed_bytes(d.delta),
            pct_cell,
            sig,
            name_w = name_w
        );
    }
}

// ---- markdown renderer -------------------------------------------------

fn render_diff_markdown(
    summary: &DiffSummary,
    budget_exceeded: &[&DiffRow],
    regressions: &[&DiffRow],
    improvements: &[&DiffRow],
) -> String {
    let mut out = String::new();
    let total_delta = summary.after_total as i128 - summary.before_total as i128;
    let total_pct = if summary.before_total == 0 {
        0.0
    } else {
        100.0 * total_delta as f64 / summary.before_total as f64
    };
    let before_tag = if summary.before_rate_bytes == 0 {
        "exact"
    } else {
        "estimated"
    };
    let after_tag = if summary.after_rate_bytes == 0 {
        "exact"
    } else {
        "estimated"
    };

    let _ = writeln!(out, "### culpert: allocation diff");
    let _ = writeln!(out);

    if summary.before_diag.dropped_samples > 0 || summary.after_diag.dropped_samples > 0 {
        let _ = writeln!(
            out,
            "> ⚠️ **Buffer overflow warning:** dropped samples detected (before: {}, after: {}). Increase `Config::buffer_capacity` for accurate diffs.",
            summary.before_diag.dropped_samples, summary.after_diag.dropped_samples
        );
        let _ = writeln!(out);
    }
    if summary.total_budget_exceeded {
        if let Some(cap) = summary.thresholds.max_total_bytes {
            let _ = writeln!(
                out,
                "> ❌ **Total budget exceeded:** {} exceeds policy `max_total_bytes` ({}).",
                format_bytes(summary.after_total),
                format_bytes(cap)
            );
            let _ = writeln!(out);
        }
    }

    if summary.baseline_paths.len() == 1 {
        let _ = writeln!(
            out,
            "- **before:** `{}` — total {} ({before_tag})",
            summary.baseline_paths[0].display(),
            format_bytes(summary.before_total)
        );
    } else {
        let _ = writeln!(
            out,
            "- **baselines ({}):** median total {} ({before_tag})",
            summary.baseline_paths.len(),
            format_bytes(summary.before_total)
        );
    }
    let _ = writeln!(
        out,
        "- **after:**  `{}` — total {} ({after_tag})",
        summary.after_path.display(),
        format_bytes(summary.after_total)
    );
    let _ = writeln!(
        out,
        "- **net Δ:** {} ({:+.2}%)",
        format_signed_bytes(total_delta),
        total_pct
    );
    if let (Some(b_exact), Some(a_exact)) = (
        summary.before_diag.exact_alloc_bytes,
        summary.after_diag.exact_alloc_bytes,
    ) {
        let edelta = a_exact as i128 - b_exact as i128;
        let retained_str = match (
            summary.before_diag.net_retained_bytes(),
            summary.after_diag.net_retained_bytes(),
        ) {
            (Some(br), Some(ar)) => format!(
                " · net retained: {} → {} (Δ {})",
                format_signed_bytes(br),
                format_signed_bytes(ar),
                format_signed_bytes(ar - br)
            ),
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "- **exact process total:** {} → {} ({}){retained_str}",
            format_bytes(b_exact),
            format_bytes(a_exact),
            format_signed_bytes(edelta),
        );
    }
    if summary.before_rate_bytes == summary.after_rate_bytes {
        let _ = writeln!(
            out,
            "- **sample rate:** {}",
            format_rate(summary.after_rate_bytes)
        );
    } else {
        let _ = writeln!(
            out,
            "- **sample rate:** before {} / after {}",
            format_rate(summary.before_rate_bytes),
            format_rate(summary.after_rate_bytes),
        );
    }
    let z_clause = if summary.thresholds.min_z > 0.0 {
        format!(" AND |z| ≥ {:.2}σ", summary.thresholds.min_z)
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "- **filter:** show changes ≥ {} AND ≥ {:.2}%{z_clause}",
        format_bytes(summary.thresholds.bytes),
        summary.thresholds.pct
    );
    if summary.thresholds.min_span_bytes > 0 {
        let _ = writeln!(
            out,
            "- **minimum span total:** {} in either profile",
            format_bytes(summary.thresholds.min_span_bytes)
        );
    }
    let _ = writeln!(out);

    if !budget_exceeded.is_empty() {
        write_diff_section_markdown(
            &mut out,
            "Budget Exceeded",
            budget_exceeded,
            summary.max_span_name_len,
            true,
        );
        let _ = writeln!(out);
    }

    write_diff_section_markdown(
        &mut out,
        "Regressions",
        regressions,
        summary.max_span_name_len,
        true,
    );

    let with_callsites: Vec<&DiffRow> = budget_exceeded
        .iter()
        .chain(regressions.iter())
        .copied()
        .filter(|r| !r.callsites.is_empty())
        .collect();
    if !with_callsites.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "<details>");
        let _ = writeln!(
            out,
            "<summary><b>Top callsite culprits in regressed spans</b></summary>"
        );
        let _ = writeln!(out);
        for row in with_callsites {
            let _ = writeln!(
                out,
                "**`{}`** ({})",
                truncate_middle(&row.name, summary.max_span_name_len),
                format_signed_bytes(row.delta)
            );
            let _ = writeln!(out);
            let _ = writeln!(out, "| Callsite | Before | After | Δ |");
            let _ = writeln!(out, "|----------|-------:|------:|--:|");
            for cs in &row.callsites {
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {} | {} |",
                    cs.label.replace('|', "\\|"),
                    format_bytes(cs.before),
                    format_bytes(cs.after),
                    format_signed_bytes(cs.delta),
                );
            }
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "</details>");
    }

    let _ = writeln!(out);
    write_diff_section_markdown(
        &mut out,
        "Improvements",
        improvements,
        summary.max_span_name_len,
        false,
    );

    if summary.quiet_count > 0 || summary.ignored_count > 0 {
        let _ = writeln!(out);
        let mut parts = Vec::new();
        if summary.quiet_count > 0 {
            parts.push(format!(
                "{} span(s) suppressed by thresholds",
                summary.quiet_count
            ));
        }
        if summary.ignored_count > 0 {
            parts.push(format!(
                "{} span(s) ignored by policy/flags",
                summary.ignored_count
            ));
        }
        let _ = writeln!(out, "<sub>{}.</sub>", parts.join(" · "));
    }

    out
}

fn write_diff_section_markdown(
    out: &mut String,
    title: &str,
    rows: &[&DiffRow],
    max_span_name_len: usize,
    is_regression: bool,
) {
    let _ = writeln!(out, "#### {title}");
    let _ = writeln!(out);
    if rows.is_empty() {
        let _ = writeln!(out, "_None._");
        return;
    }
    let _ = writeln!(
        out,
        "| Span | Before | After | Δ | Δ% | Noise (±1σ) | Signal |"
    );
    let _ = writeln!(
        out,
        "|------|-------:|------:|--:|---:|------------:|:------:|"
    );
    for d in rows {
        let pct_cell = match (d.kind, d.pct) {
            (DiffKind::BudgetExceeded, _) => {
                if let Some(cap) = d.max_bytes {
                    format!("**>{}**", format_bytes(cap))
                } else {
                    "**budget**".to_string()
                }
            }
            (DiffKind::New, _) => "_new_".to_string(),
            (DiffKind::Gone, _) => "_gone_".to_string(),
            (_, Some(p)) => format!("{p:+.2}%"),
            (_, None) => "—".to_string(),
        };
        let noise_cell = if d.se_bytes <= 0.0 {
            "±0 B".to_string()
        } else {
            format!("±{}", format_bytes(d.se_bytes.round() as u64))
        };
        let sig_cell = format_signal_markdown(d.se_bytes, d.z_score, is_regression);
        let display_name = truncate_middle(&d.name, max_span_name_len);
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {} |",
            display_name,
            format_bytes(d.before),
            format_bytes(d.after),
            format_signed_bytes(d.delta),
            pct_cell,
            noise_cell,
            sig_cell,
        );
    }
}

// ---- json renderer -----------------------------------------------------

fn render_diff_json(
    summary: &DiffSummary,
    diffs: &[DiffRow],
    before_profile: &proto::Profile,
    after_profile: &proto::Profile,
    had_regressions: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let rows: Vec<Value> = diffs
        .iter()
        .map(|d| {
            let mut obj = json!({
                "name": d.name,
                "before": d.before,
                "after": d.after,
                "delta": d.delta,
                "pct": d.pct,
                "se_bytes": d.se_bytes.round() as u64,
                "z_score": d.z_score,
                "kind": d.kind.as_str(),
            });
            if let Some(cap) = d.max_bytes {
                obj["max_bytes"] = json!(cap);
            }
            if !d.callsites.is_empty() {
                obj["callsites"] = json!(d
                    .callsites
                    .iter()
                    .map(|c| json!({
                        "label": c.label,
                        "before": c.before,
                        "after": c.after,
                        "delta": c.delta,
                    }))
                    .collect::<Vec<_>>());
            }
            obj
        })
        .collect();

    let budget_exceeded = diffs
        .iter()
        .filter(|d| d.kind == DiffKind::BudgetExceeded)
        .count();
    let regressions = diffs
        .iter()
        .filter(|d| matches!(d.kind, DiffKind::Regression | DiffKind::New))
        .count();
    let improvements = diffs
        .iter()
        .filter(|d| matches!(d.kind, DiffKind::Improvement | DiffKind::Gone))
        .count();

    let out = json!({
        "schema_version": 1,
        "before": {
            "path": summary.baseline_paths[0].display().to_string(),
            "baseline_count": summary.baseline_paths.len(),
            "total_bytes": summary.before_total,
            "rate_bytes": summary.before_rate_bytes,
            "dropped_samples": summary.before_diag.dropped_samples,
            "duration_nanos": summary.before_diag.duration_nanos,
            "exact_alloc_bytes": summary.before_diag.exact_alloc_bytes,
            "exact_dealloc_bytes": summary.before_diag.exact_dealloc_bytes,
            "net_retained_bytes": summary.before_diag.net_retained_bytes(),
            "metadata": pprof::metadata(before_profile),
        },
        "after": {
            "path": summary.after_path.display().to_string(),
            "total_bytes": summary.after_total,
            "rate_bytes": summary.after_rate_bytes,
            "dropped_samples": summary.after_diag.dropped_samples,
            "duration_nanos": summary.after_diag.duration_nanos,
            "exact_alloc_bytes": summary.after_diag.exact_alloc_bytes,
            "exact_dealloc_bytes": summary.after_diag.exact_dealloc_bytes,
            "net_retained_bytes": summary.after_diag.net_retained_bytes(),
            "metadata": pprof::metadata(after_profile),
        },
        "rate_bytes": summary.after_rate_bytes,
        "thresholds": {
            "bytes": summary.thresholds.bytes,
            "pct": summary.thresholds.pct,
            "min_span_bytes": summary.thresholds.min_span_bytes,
            "min_z": summary.thresholds.min_z,
            "min_profile_bytes": summary.thresholds.min_profile_bytes,
            "max_total_bytes": summary.thresholds.max_total_bytes,
        },
        "rows": rows,
        "summary": {
            "budget_exceeded": budget_exceeded,
            "total_budget_exceeded": summary.total_budget_exceeded,
            "regressions": regressions,
            "improvements": improvements,
            "quiet": summary.quiet_count,
            "ignored": summary.ignored_count,
            "had_regressions": had_regressions,
            "total_delta_bytes":
                summary.after_total as i128 - summary.before_total as i128,
        },
    });

    Ok(serde_json::to_string_pretty(&out)?)
}

// ---- cycle-safe diff tree ----------------------------------------------

struct DiffTreeNode {
    name: String,
    self_before: u64,
    self_after: u64,
    self_before_var: f64,
    self_after_var: f64,
    kind: DiffKind,
    children: Vec<DiffTreeNode>,
}

fn subtree_diff_before(n: &DiffTreeNode) -> u64 {
    n.self_before
        .saturating_add(n.children.iter().map(subtree_diff_before).sum())
}

fn subtree_diff_after(n: &DiffTreeNode) -> u64 {
    n.self_after
        .saturating_add(n.children.iter().map(subtree_diff_after).sum())
}

fn subtree_diff_before_var(n: &DiffTreeNode) -> f64 {
    n.self_before_var + n.children.iter().map(subtree_diff_before_var).sum::<f64>()
}

fn subtree_diff_after_var(n: &DiffTreeNode) -> f64 {
    n.self_after_var + n.children.iter().map(subtree_diff_after_var).sum::<f64>()
}

type SpanPairMap = HashMap<(Option<String>, String), PairAcc>;
type ChildSpec = (String, u64, u64, f64, f64);

fn build_diff_tree(
    baseline_profiles: &[proto::Profile],
    after_profile: &proto::Profile,
    policy: &Policy,
    base_rule: ResolvedSpanRule,
    extra_ignores: &[String],
) -> Vec<DiffTreeNode> {
    let baseline_pairs: Vec<(SpanPairMap, u64)> = baseline_profiles
        .iter()
        .map(|p| (extract_span_pairs(p), profile_rate_bytes(p)))
        .collect();
    let after_pairs = extract_span_pairs(after_profile);
    let after_rate = profile_rate_bytes(after_profile);

    let mut all_keys: HashSet<(Option<String>, String)> = HashSet::new();
    for (m, _) in &baseline_pairs {
        for k in m.keys() {
            all_keys.insert(k.clone());
        }
    }
    for k in after_pairs.keys() {
        all_keys.insert(k.clone());
    }

    let mut by_parent: HashMap<Option<String>, Vec<ChildSpec>> = HashMap::new();
    for (parent, name) in all_keys {
        let obs: Vec<(u64, f64, u64)> = baseline_pairs
            .iter()
            .map(|(m, rate)| {
                m.get(&(parent.clone(), name.clone()))
                    .map(|a| (a.bytes_total, a.variance, *rate))
                    .unwrap_or((0, 0.0, *rate))
            })
            .collect();
        let est = summarize_baseline(&obs);
        let after_acc = after_pairs
            .get(&(parent.clone(), name.clone()))
            .copied()
            .unwrap_or_default();
        by_parent.entry(parent).or_default().push((
            name,
            est.bytes,
            after_acc.bytes_total,
            est.baseline_variance + est.empirical_variance,
            after_acc.variance,
        ));
    }

    let mut visiting = HashSet::new();
    build_diff_subtree(
        None,
        &by_parent,
        &mut visiting,
        policy,
        base_rule,
        extra_ignores,
        after_rate,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_diff_subtree(
    parent: Option<&str>,
    by_parent: &HashMap<Option<String>, Vec<ChildSpec>>,
    visiting: &mut HashSet<String>,
    policy: &Policy,
    base_rule: ResolvedSpanRule,
    extra_ignores: &[String],
    after_rate: u64,
) -> Vec<DiffTreeNode> {
    let key = parent.map(|s| s.to_string());
    let Some(children) = by_parent.get(&key) else {
        return Vec::new();
    };
    let mut nodes: Vec<DiffTreeNode> = children
        .iter()
        .map(|(name, before, after, bvar, avar)| {
            // Cycle guard prevents stack overflow on recursive span trees.
            let sub = if visiting.insert(name.clone()) {
                let c = build_diff_subtree(
                    Some(name),
                    by_parent,
                    visiting,
                    policy,
                    base_rule,
                    extra_ignores,
                    after_rate,
                );
                visiting.remove(name);
                c
            } else {
                Vec::new()
            };

            let mut node = DiffTreeNode {
                name: name.clone(),
                self_before: *before,
                self_after: *after,
                self_before_var: *bvar,
                self_after_var: *avar,
                kind: DiffKind::Quiet,
                children: sub,
            };

            let sb = subtree_diff_before(&node);
            let sa = subtree_diff_after(&node);
            let delta = sa as i128 - sb as i128;
            let pct_val = if sb == 0 {
                None
            } else {
                Some(100.0 * delta as f64 / sb as f64)
            };
            let se = (subtree_diff_before_var(&node)
                + subtree_diff_after_var(&node)
                + if sa == 0 && after_rate > 0 {
                    (after_rate as f64).powi(2)
                } else {
                    0.0
                })
            .sqrt();
            let z = z_score(delta, se);
            let rule = policy.resolve(&node.name, base_rule, extra_ignores);
            node.kind = classify(sb, sa, delta, pct_val, z, &rule);
            node
        })
        .collect();

    nodes.sort_by(|a, b| {
        let da = (subtree_diff_after(a) as i128 - subtree_diff_before(a) as i128).unsigned_abs();
        let db = (subtree_diff_after(b) as i128 - subtree_diff_before(b) as i128).unsigned_abs();
        db.cmp(&da).then_with(|| a.name.cmp(&b.name))
    });
    nodes
}

fn visible_diff_nodes(nodes: &[DiffTreeNode], min_span_bytes: u64) -> Vec<&DiffTreeNode> {
    nodes
        .iter()
        .filter(|node| {
            node.kind != DiffKind::Ignored
                && subtree_diff_before(node).max(subtree_diff_after(node)) >= min_span_bytes
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_diff_node(
    out: &mut String,
    node: &DiffTreeNode,
    prefix: &str,
    is_last: bool,
    depth: usize,
    top: usize,
    min_span_bytes: u64,
    max_span_name_len: usize,
) {
    let connector = if depth == 0 {
        ""
    } else if is_last {
        "└─ "
    } else {
        "├─ "
    };
    let before = subtree_diff_before(node);
    let after = subtree_diff_after(node);
    let delta = after as i128 - before as i128;
    let pct = if before == 0 {
        None
    } else {
        Some(100.0 * delta as f64 / before as f64)
    };
    let pct_str = match (node.kind, pct) {
        (DiffKind::BudgetExceeded, _) => "BUDGET".to_string(),
        (_, Some(p)) => format!("{p:+.2}%"),
        (_, None) if after > 0 => "NEW".to_string(),
        (_, None) => "—".to_string(),
    };
    let tag = match node.kind {
        DiffKind::BudgetExceeded => " !",
        DiffKind::Regression | DiffKind::New => " ▲",
        DiffKind::Improvement | DiffKind::Gone => " ▼",
        DiffKind::Quiet | DiffKind::Ignored => "",
    };

    let display_name = truncate_middle(&node.name, max_span_name_len);
    let label = format!("{prefix}{connector}{display_name}");
    let label_chars = label.chars().count();
    let pad = 40usize.saturating_sub(label_chars);

    let _ = writeln!(
        out,
        "{label}{:pad$}  {:>12}  {:>12}  {:>12}  {:>9}{tag}",
        "",
        format_bytes(before),
        format_bytes(after),
        format_signed_bytes(delta),
        pct_str,
        pad = pad
    );

    let new_prefix = if depth == 0 {
        String::new()
    } else {
        format!("{prefix}{}", if is_last { "   " } else { "│  " })
    };

    let children = visible_diff_nodes(&node.children, min_span_bytes);
    let visible: Vec<&DiffTreeNode> = children.iter().copied().take(top).collect();
    for (i, child) in visible.iter().enumerate() {
        render_diff_node(
            out,
            child,
            &new_prefix,
            i + 1 == visible.len(),
            depth + 1,
            top,
            min_span_bytes,
            max_span_name_len,
        );
    }
    if children.len() > top {
        let _ = writeln!(
            out,
            "{new_prefix}... ({} more children hidden)",
            children.len() - top
        );
    }
}

fn render_diff_tree_text(summary: &DiffSummary, roots: &[DiffTreeNode], top: usize) -> String {
    let mut out = String::new();
    let total_delta = summary.after_total as i128 - summary.before_total as i128;
    let total_pct = if summary.before_total == 0 {
        0.0
    } else {
        100.0 * total_delta as f64 / summary.before_total as f64
    };

    let _ = writeln!(out, "Allocation diff (tree view):");
    if summary.baseline_paths.len() == 1 {
        let _ = writeln!(out, "  before:  {}", summary.baseline_paths[0].display());
    } else {
        let _ = writeln!(
            out,
            "  before:  {} baselines (median)",
            summary.baseline_paths.len()
        );
    }
    let _ = writeln!(
        out,
        "           total {} (estimated)",
        format_bytes(summary.before_total)
    );
    let _ = writeln!(out, "  after:   {}", summary.after_path.display());
    let _ = writeln!(
        out,
        "           total {} (estimated)  Δ = {}  ({:+.2}%)",
        format_bytes(summary.after_total),
        format_signed_bytes(total_delta),
        total_pct
    );
    let _ = writeln!(out, "  rate:    {}", format_rate(summary.after_rate_bytes));
    if summary.thresholds.min_span_bytes > 0 {
        let _ = writeln!(
            out,
            "  minimum subtree total: {} in either profile",
            format_bytes(summary.thresholds.min_span_bytes)
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{:<40}  {:>12}  {:>12}  {:>12}  {:>9}",
        "span", "before", "after", "Δ", "Δ%"
    );
    let _ = writeln!(
        out,
        "{:-<40}  {:->12}  {:->12}  {:->12}  {:->9}",
        "", "", "", "", ""
    );
    let visible = visible_diff_nodes(roots, summary.thresholds.min_span_bytes);
    for (i, root) in visible.iter().enumerate() {
        render_diff_node(
            &mut out,
            root,
            "",
            i + 1 == visible.len(),
            0,
            top,
            summary.thresholds.min_span_bytes,
            summary.max_span_name_len,
        );
    }
    out
}

fn render_diff_tree_markdown(summary: &DiffSummary, roots: &[DiffTreeNode], top: usize) -> String {
    let mut out = String::new();
    let total_delta = summary.after_total as i128 - summary.before_total as i128;
    let total_pct = if summary.before_total == 0 {
        0.0
    } else {
        100.0 * total_delta as f64 / summary.before_total as f64
    };

    let _ = writeln!(out, "### culpert: allocation diff (tree view)");
    let _ = writeln!(out);
    if summary.baseline_paths.len() == 1 {
        let _ = writeln!(
            out,
            "- **before:** `{}` — total {} (estimated)",
            summary.baseline_paths[0].display(),
            format_bytes(summary.before_total)
        );
    } else {
        let _ = writeln!(
            out,
            "- **baselines ({}):** median total {} (estimated)",
            summary.baseline_paths.len(),
            format_bytes(summary.before_total)
        );
    }
    let _ = writeln!(
        out,
        "- **after:**  `{}` — total {} (estimated)",
        summary.after_path.display(),
        format_bytes(summary.after_total)
    );
    let _ = writeln!(
        out,
        "- **net Δ:** {} ({:+.2}%)",
        format_signed_bytes(total_delta),
        total_pct
    );
    let _ = writeln!(
        out,
        "- **sample rate:** {}",
        format_rate(summary.after_rate_bytes)
    );
    if summary.thresholds.min_span_bytes > 0 {
        let _ = writeln!(
            out,
            "- **minimum subtree total:** {} in either profile",
            format_bytes(summary.thresholds.min_span_bytes)
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "```");
    let _ = writeln!(
        out,
        "{:<40}  {:>12}  {:>12}  {:>12}  {:>9}",
        "span", "before", "after", "Δ", "Δ%"
    );
    let _ = writeln!(
        out,
        "{:-<40}  {:->12}  {:->12}  {:->12}  {:->9}",
        "", "", "", "", ""
    );
    let visible = visible_diff_nodes(roots, summary.thresholds.min_span_bytes);
    for (i, root) in visible.iter().enumerate() {
        render_diff_node(
            &mut out,
            root,
            "",
            i + 1 == visible.len(),
            0,
            top,
            summary.thresholds.min_span_bytes,
            summary.max_span_name_len,
        );
    }
    let _ = writeln!(out, "```");
    out
}
