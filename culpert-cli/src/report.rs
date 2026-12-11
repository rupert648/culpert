//! `culpert report` and `culpert info` subcommands.

use crate::bytes::{
    format_bytes, format_duration_ns, format_rate, format_signed_bytes, pct, truncate_end,
    truncate_middle,
};
use crate::profile::{
    aggregate_by_span, aggregate_callsites, build_tree, label_str, load_profile,
    profile_rate_bytes, string_index, subtree_bytes, subtree_samples, CallsiteFilter, CallsiteRow,
    SpanRow, TreeNode,
};
use culpert::pprof;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum ReportFormat {
    Text,
    Json,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum InfoFormat {
    Text,
    Json,
}

// ---- report ------------------------------------------------------------

pub fn run_tree(
    path: &Path,
    top: usize,
    max_span_name_len: usize,
    format: ReportFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = load_profile(path)?;
    let rate_bytes = profile_rate_bytes(&profile);
    let diag = pprof::diagnostics(&profile);
    let roots = build_tree(&profile);

    let total_samples: u64 = roots.iter().map(subtree_samples).sum();
    let total_bytes: u64 = roots.iter().map(subtree_bytes).sum();

    if matches!(format, ReportFormat::Json) {
        let out = json!({
            "schema_version": 1,
            "view": "tree",
            "path": path.display().to_string(),
            "rate_bytes": rate_bytes,
            "total_samples": total_samples,
            "total_bytes": total_bytes,
            "dropped_samples": diag.dropped_samples,
            "duration_nanos": diag.duration_nanos,
            "exact_alloc_bytes": diag.exact_alloc_bytes,
            "exact_dealloc_bytes": diag.exact_dealloc_bytes,
            "net_retained_bytes": diag.net_retained_bytes(),
            "metadata": pprof::metadata(&profile),
            "tree": roots.iter().map(tree_node_json).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!(
        "Hierarchical span report ({} samples, sample rate {}):",
        total_samples,
        format_rate(rate_bytes)
    );
    if diag.dropped_samples > 0 {
        println!(
            "  WARNING: {} sample(s) dropped due to per-thread buffer overflow — totals under-count allocations!",
            diag.dropped_samples
        );
    }
    println!(
        "  Tree shows span_name groupings under their parents (from\n  \
           `span_parent_id` labels emitted by whichever SpanContext was\n  \
           installed). `bytes` is the Bernstein-corrected, unbiased\n  \
           estimate of allocated bytes (exact when rate = 0).\n  \
           Use --flat for a simple sorted-by-bytes table without hierarchy."
    );
    println!();

    for (i, root) in roots.iter().enumerate() {
        render_node(
            root,
            "",
            i + 1 == roots.len(),
            0,
            top,
            total_bytes,
            max_span_name_len,
        );
    }
    Ok(())
}

fn tree_node_json(node: &TreeNode) -> Value {
    json!({
        "name": node.name,
        "self_bytes": node.bytes_total,
        "self_samples": node.samples,
        "subtree_bytes": subtree_bytes(node),
        "subtree_samples": subtree_samples(node),
        "children": node.children.iter().map(tree_node_json).collect::<Vec<_>>(),
    })
}

fn render_node(
    node: &TreeNode,
    prefix: &str,
    is_last: bool,
    depth: usize,
    top: usize,
    total_bytes: u64,
    max_span_name_len: usize,
) {
    let connector = if depth == 0 {
        ""
    } else if is_last {
        "└─ "
    } else {
        "├─ "
    };
    let subtree = subtree_bytes(node);
    let pct_val = pct(subtree, total_bytes);
    let self_only = node.bytes_total;

    let display_name = truncate_middle(&node.name, max_span_name_len);
    let label = format!("{prefix}{connector}{display_name}");
    let label_chars = label.chars().count();
    let pad = 42usize.saturating_sub(label_chars);

    println!(
        "{label}{:pad$}  {:>12}  {:>6.2}%  (self {})",
        "",
        format_bytes(subtree),
        pct_val,
        format_bytes(self_only),
        pad = pad
    );

    let new_prefix = if depth == 0 {
        String::new()
    } else {
        format!("{prefix}{}", if is_last { "   " } else { "│  " })
    };

    let visible: Vec<&TreeNode> = node.children.iter().take(top).collect();
    for (i, child) in visible.iter().enumerate() {
        render_node(
            child,
            &new_prefix,
            i + 1 == visible.len(),
            depth + 1,
            top,
            total_bytes,
            max_span_name_len,
        );
    }
    if node.children.len() > top {
        println!(
            "{new_prefix}... ({} more children hidden)",
            node.children.len() - top
        );
    }
}

pub fn run_top_spans(
    path: &Path,
    top: usize,
    max_span_name_len: usize,
    format: ReportFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = load_profile(path)?;
    let rate_bytes = profile_rate_bytes(&profile);
    let diag = pprof::diagnostics(&profile);
    let mut rows = aggregate_by_span(&profile);

    rows.sort_by_key(|r| std::cmp::Reverse(r.bytes_total));

    let total_bytes: u64 = rows.iter().map(|r| r.bytes_total).sum();
    let total_samples: u64 = rows.iter().map(|r| r.samples).sum();

    if matches!(format, ReportFormat::Json) {
        let out = json!({
            "schema_version": 1,
            "view": "flat",
            "path": path.display().to_string(),
            "rate_bytes": rate_bytes,
            "total_samples": total_samples,
            "total_bytes": total_bytes,
            "dropped_samples": diag.dropped_samples,
            "duration_nanos": diag.duration_nanos,
            "exact_alloc_bytes": diag.exact_alloc_bytes,
            "exact_dealloc_bytes": diag.exact_dealloc_bytes,
            "net_retained_bytes": diag.net_retained_bytes(),
            "metadata": pprof::metadata(&profile),
            "spans": rows.iter().take(top).map(|r| json!({
                "name": r.name,
                "samples": r.samples,
                "bytes": r.bytes_total,
                "pct": pct(r.bytes_total, total_bytes),
                "se_bytes": r.variance.sqrt().round() as u64,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!(
        "Top spans by allocation ({} samples, sample rate {}):",
        total_samples,
        format_rate(rate_bytes)
    );
    if diag.dropped_samples > 0 {
        println!(
            "  WARNING: {} sample(s) dropped due to per-thread buffer overflow!",
            diag.dropped_samples
        );
    }
    println!(
        "  `bytes` is the Bernstein-corrected, unbiased estimate of total bytes\n  \
           allocated under each span (exact when rate = 0)."
    );
    println!();
    print_span_table(&rows, total_bytes, top, max_span_name_len);
    Ok(())
}

fn print_span_table(rows: &[SpanRow], total_bytes: u64, top: usize, max_span_name_len: usize) {
    let display_names: Vec<String> = rows
        .iter()
        .take(top)
        .map(|r| truncate_middle(&r.name, max_span_name_len))
        .collect();
    let name_w = display_names
        .iter()
        .map(|n| n.chars().count())
        .max()
        .unwrap_or(10)
        .max(10);

    println!(
        "  {:<name_w$}  {:>10}  {:>14}  {:>7}",
        "span",
        "samples",
        "bytes",
        "bytes %",
        name_w = name_w
    );
    println!(
        "  {:-<name_w$}  {:->10}  {:->14}  {:->7}",
        "",
        "",
        "",
        "",
        name_w = name_w
    );

    for (row, display_name) in rows.iter().take(top).zip(&display_names) {
        let bytes_pct = pct(row.bytes_total, total_bytes);
        println!(
            "  {:<name_w$}  {:>10}  {:>14}  {:>6.2}%",
            display_name,
            row.samples,
            format_bytes(row.bytes_total),
            bytes_pct,
            name_w = name_w,
        );
    }

    if rows.len() > top {
        println!("  ... ({} more rows hidden)", rows.len() - top);
    }
}

pub fn run_callsites(
    path: &Path,
    filter: CallsiteFilter,
    top: usize,
    format: ReportFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = load_profile(path)?;
    let rate_bytes = profile_rate_bytes(&profile);
    let mut rows = aggregate_callsites(&profile, &filter);

    rows.sort_by_key(|r| std::cmp::Reverse(r.bytes_total));
    let total_bytes: u64 = rows.iter().map(|r| r.bytes_total).sum();

    if matches!(format, ReportFormat::Json) {
        let scope = match &filter {
            CallsiteFilter::WithSpan(name) => json!({ "span": name }),
            CallsiteFilter::NoSpan => json!({ "span": null }),
        };
        let out = json!({
            "schema_version": 1,
            "view": "callsites",
            "path": path.display().to_string(),
            "rate_bytes": rate_bytes,
            "filter": scope,
            "total_bytes": total_bytes,
            "callsites": rows.iter().take(top).map(|r| json!({
                "label": r.label,
                "samples": r.samples,
                "bytes": r.bytes_total,
                "pct": pct(r.bytes_total, total_bytes),
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let header = match &filter {
        CallsiteFilter::WithSpan(name) => {
            format!(
                "Top callsites within span {name:?} (sample rate {}):",
                format_rate(rate_bytes)
            )
        }
        CallsiteFilter::NoSpan => format!(
            "Top callsites in unattributed samples — outside any span \
             (sample rate {}):",
            format_rate(rate_bytes)
        ),
    };

    if rows.is_empty() {
        match &filter {
            CallsiteFilter::WithSpan(name) => {
                println!("No samples found for span_name = {name:?}.")
            }
            CallsiteFilter::NoSpan => {
                println!("No unattributed samples — every sample has a span_name.")
            }
        }
        return Ok(());
    }

    println!("{header}");
    println!();
    print_callsite_table(&rows, total_bytes, top);
    Ok(())
}

fn print_callsite_table(rows: &[CallsiteRow], total_bytes: u64, top: usize) {
    let label_w = rows
        .iter()
        .take(top)
        .map(|r| r.label.chars().count())
        .max()
        .unwrap_or(20)
        .clamp(20, 80);

    println!(
        "  {:<label_w$}  {:>10}  {:>14}  {:>7}",
        "callsite",
        "samples",
        "bytes",
        "bytes %",
        label_w = label_w
    );
    println!(
        "  {:-<label_w$}  {:->10}  {:->14}  {:->7}",
        "",
        "",
        "",
        "",
        label_w = label_w
    );

    for row in rows.iter().take(top) {
        let truncated = truncate_end(&row.label, label_w);
        let bytes_pct = pct(row.bytes_total, total_bytes);
        println!(
            "  {:<label_w$}  {:>10}  {:>14}  {:>6.2}%",
            truncated,
            row.samples,
            format_bytes(row.bytes_total),
            bytes_pct,
            label_w = label_w,
        );
    }

    if rows.len() > top {
        println!("  ... ({} more rows hidden)", rows.len() - top);
    }
}

// ---- info --------------------------------------------------------------

/// Print embedded metadata + a summary of a culpert profile, optionally as
/// JSON (`--format json`) and optionally enforcing `--min-profile-bytes`.
/// Returns exit code (`0` on success, `1` if below `--min-profile-bytes`).
pub fn run_info(
    path: &Path,
    format: InfoFormat,
    min_profile_bytes: u64,
) -> Result<i32, Box<dyn std::error::Error>> {
    let profile = load_profile(path)?;

    let sample_count: u64 = profile
        .sample
        .iter()
        .filter_map(|s| s.value.first())
        .map(|&v| v.max(0) as u64)
        .sum();
    let total_bytes: u64 = profile
        .sample
        .iter()
        .filter_map(|s| s.value.get(1))
        .map(|&v| v.max(0) as u64)
        .sum();

    let span_name_key = string_index(&profile, "span_name");
    let mut unique_spans: BTreeSet<&str> = BTreeSet::new();
    for sample in &profile.sample {
        if let Some(name) = span_name_key.and_then(|k| label_str(sample, k, &profile)) {
            unique_spans.insert(name);
        }
    }

    let rate_bytes = profile_rate_bytes(&profile);
    let metadata = pprof::metadata(&profile);
    let diag = pprof::diagnostics(&profile);
    let below_min = min_profile_bytes > 0 && total_bytes < min_profile_bytes;

    match format {
        InfoFormat::Json => {
            let out = json!({
                "schema_version": 1,
                "path": path.display().to_string(),
                "rate_bytes": rate_bytes,
                "total_samples": sample_count,
                "total_bytes": total_bytes,
                "unique_spans": unique_spans.len(),
                "dropped_samples": diag.dropped_samples,
                "duration_nanos": diag.duration_nanos,
                "exact_alloc_bytes": diag.exact_alloc_bytes,
                "exact_alloc_count": diag.exact_alloc_count,
                "exact_dealloc_bytes": diag.exact_dealloc_bytes,
                "exact_dealloc_count": diag.exact_dealloc_count,
                "net_retained_bytes": diag.net_retained_bytes(),
                "below_min_profile_bytes": below_min,
                "metadata": metadata,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        InfoFormat::Text => {
            println!("File:            {}", path.display());
            println!("Sample rate:     {}", format_rate(rate_bytes));
            println!("Total samples:   {sample_count}");
            println!("Total bytes:     {}", format_bytes(total_bytes));
            println!("Unique spans:    {}", unique_spans.len());
            if diag.duration_nanos > 0 {
                println!(
                    "Duration:        {}",
                    format_duration_ns(diag.duration_nanos)
                );
            }
            if let Some(exact_alloc) = diag.exact_alloc_bytes {
                let count_suffix = diag
                    .exact_alloc_count
                    .map(|c| format!(" ({c} allocs)"))
                    .unwrap_or_default();
                println!(
                    "Exact alloc:     {}{count_suffix}",
                    format_bytes(exact_alloc)
                );
            }
            if let Some(exact_dealloc) = diag.exact_dealloc_bytes {
                let retained = diag
                    .net_retained_bytes()
                    .map(|r| format!("  (net retained: {})", format_signed_bytes(r)))
                    .unwrap_or_default();
                println!("Exact dealloc:   {}{retained}", format_bytes(exact_dealloc));
            }
            if diag.dropped_samples > 0 {
                println!(
                    "Dropped samples: {}  (WARNING: buffer overflow — increase Config::buffer_capacity)",
                    diag.dropped_samples
                );
            }

            if metadata.is_empty() {
                println!();
                println!(
                    "Metadata:        (none — install with Config {{ metadata: ... }} to embed)"
                );
            } else {
                println!();
                println!("Metadata:");
                let mut pairs: Vec<(&String, &String)> = metadata.iter().collect();
                pairs.sort_by(|a, b| a.0.cmp(b.0));
                let key_w = pairs.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
                for (k, v) in pairs {
                    println!("  {k:<key_w$}  {v}");
                }
            }
        }
    }

    if below_min {
        eprintln!(
            "error: profile total {} is below --min-profile-bytes {}",
            format_bytes(total_bytes),
            format_bytes(min_profile_bytes)
        );
        return Ok(1);
    }

    Ok(0)
}
