//! Profile loading, span/callsite aggregation, cycle-safe hierarchy building,
//! and multi-profile merging (`culpert merge`).

use crate::stats::bucket_variance;
use culpert::pprof::{self, is_machinery, proto};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

pub fn load_profile(path: &Path) -> Result<proto::Profile, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(pprof::decode_gzipped(&bytes)?)
}

pub fn string_index(profile: &proto::Profile, needle: &str) -> Option<i64> {
    profile
        .string_table
        .iter()
        .position(|s| s == needle)
        .map(|i| i as i64)
}

pub fn label_num(sample: &proto::Sample, key: i64) -> Option<i64> {
    sample.label.iter().find(|l| l.key == key).map(|l| l.num)
}

pub fn label_str<'a>(
    sample: &'a proto::Sample,
    key: i64,
    profile: &'a proto::Profile,
) -> Option<&'a str> {
    sample
        .label
        .iter()
        .find(|l| l.key == key)
        .and_then(|l| profile.string_table.get(l.str as usize).map(String::as_str))
}

/// Profile sampling rate in bytes (`0` means exact / unsampled mode).
pub fn profile_rate_bytes(profile: &proto::Profile) -> u64 {
    profile.period.max(0) as u64
}

// ---- per-span flat aggregation -----------------------------------------

#[derive(Clone, Debug)]
pub struct SpanRow {
    pub name: String,
    pub samples: u64,
    /// Bernstein-corrected, unbiased estimate of total bytes allocated under
    /// this span (exact when `rate_bytes == 0`).
    pub bytes_total: u64,
    /// Estimated Horvitz-Thompson sampling variance (`bytes^2`).
    pub variance: f64,
}

pub fn aggregate_by_span(profile: &proto::Profile) -> Vec<SpanRow> {
    let span_name_key = string_index(profile, "span_name");
    let rate = profile_rate_bytes(profile);

    let mut by_name: HashMap<String, SpanRow> = HashMap::new();
    for sample in &profile.sample {
        let count = sample.value.first().copied().unwrap_or(0).max(0) as u64;
        let bytes = sample.value.get(1).copied().unwrap_or(0).max(0) as u64;

        // Skip zero-value synthetic parent-span marker samples.
        if count == 0 && bytes == 0 {
            continue;
        }

        let name = span_name_key
            .and_then(|k| sample.label.iter().find(|l| l.key == k))
            .and_then(|label| profile.string_table.get(label.str as usize))
            .cloned()
            .unwrap_or_else(|| "(no span)".to_string());

        let var = bucket_variance(count, bytes, rate);

        let row = by_name.entry(name.clone()).or_insert(SpanRow {
            name,
            samples: 0,
            bytes_total: 0,
            variance: 0.0,
        });
        row.samples = row.samples.saturating_add(count);
        row.bytes_total = row.bytes_total.saturating_add(bytes);
        row.variance += var;
    }

    by_name.into_values().collect()
}

// ---- per-span callsite aggregation -------------------------------------

/// Selection criterion for a callsite report or diff drill-down.
pub enum CallsiteFilter {
    /// Only include samples tagged with `span_name = <this>`.
    WithSpan(String),
    /// Only include samples that have no `span_name` label.
    NoSpan,
}

#[derive(Clone, Debug)]
pub struct CallsiteRow {
    pub label: String,
    pub samples: u64,
    pub bytes_total: u64,
}

pub fn aggregate_callsites(profile: &proto::Profile, filter: &CallsiteFilter) -> Vec<CallsiteRow> {
    let span_name_key = string_index(profile, "span_name");

    let target_idx: Option<i64> = match filter {
        CallsiteFilter::WithSpan(name) => {
            if name == "(no span)" {
                return aggregate_callsites(profile, &CallsiteFilter::NoSpan);
            }
            match profile.string_table.iter().position(|s| s == name) {
                Some(i) => Some(i as i64),
                None => return Vec::new(),
            }
        }
        CallsiteFilter::NoSpan => None,
    };

    let want = |sample: &proto::Sample| -> bool {
        match (filter, span_name_key, target_idx) {
            (CallsiteFilter::WithSpan(_), Some(key), Some(target)) => {
                sample.label.iter().any(|l| l.key == key && l.str == target)
            }
            (CallsiteFilter::NoSpan, Some(key), _) => !sample.label.iter().any(|l| l.key == key),
            (CallsiteFilter::NoSpan, None, _) => true,
            (CallsiteFilter::WithSpan(_), _, _) => false,
        }
    };

    let location_by_id: HashMap<u64, &proto::Location> =
        profile.location.iter().map(|l| (l.id, l)).collect();
    let function_by_id: HashMap<u64, &proto::Function> =
        profile.function.iter().map(|f| (f.id, f)).collect();

    let mut by_callsite: HashMap<String, CallsiteRow> = HashMap::new();

    for sample in &profile.sample {
        if !want(sample) {
            continue;
        }

        let count = sample.value.first().copied().unwrap_or(0).max(0) as u64;
        let bytes = sample.value.get(1).copied().unwrap_or(0).max(0) as u64;
        if count == 0 && bytes == 0 {
            continue;
        }

        let callsite_label =
            format_leaf_callsite(sample, profile, &location_by_id, &function_by_id);

        let row = by_callsite
            .entry(callsite_label.clone())
            .or_insert(CallsiteRow {
                label: callsite_label,
                samples: 0,
                bytes_total: 0,
            });
        row.samples = row.samples.saturating_add(count);
        row.bytes_total = row.bytes_total.saturating_add(bytes);
    }

    by_callsite.into_values().collect()
}

/// Format the leaf non-machinery frame of a sample as `func  (file:line)`.
pub fn format_leaf_callsite(
    sample: &proto::Sample,
    profile: &proto::Profile,
    location_by_id: &HashMap<u64, &proto::Location>,
    function_by_id: &HashMap<u64, &proto::Function>,
) -> String {
    for &loc_id in &sample.location_id {
        let Some(location) = location_by_id.get(&loc_id) else {
            continue;
        };
        let Some(line) = location.line.first() else {
            continue;
        };
        let Some(function) = function_by_id.get(&line.function_id) else {
            continue;
        };

        let name = profile
            .string_table
            .get(function.name as usize)
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("<anon>");

        if is_machinery(name) {
            continue;
        }

        let file = profile
            .string_table
            .get(function.filename as usize)
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty());

        return match (file, line.line) {
            (Some(file), 0) => format!("{name}  ({file})"),
            (Some(file), n) => format!("{name}  ({file}:{n})"),
            (None, _) => name.to_string(),
        };
    }
    "<all-machinery stack>".to_string()
}

// ---- hierarchical span tree (cycle-safe!) ------------------------------

#[derive(Clone, Debug)]
pub struct TreeNode {
    pub name: String,
    pub samples: u64,
    pub bytes_total: u64,
    pub children: Vec<TreeNode>,
}

#[derive(Default, Clone, Copy)]
pub struct PairAcc {
    pub samples: u64,
    pub bytes_total: u64,
    pub variance: f64,
}

pub fn subtree_bytes(node: &TreeNode) -> u64 {
    node.bytes_total
        .saturating_add(node.children.iter().map(subtree_bytes).sum())
}

pub fn subtree_samples(node: &TreeNode) -> u64 {
    node.samples
        .saturating_add(node.children.iter().map(subtree_samples).sum())
}

/// Extract `(parent_name, name) -> PairAcc` with `<unknown:...>` parent
/// grouping applied consistently across both `culpert report` and
/// `culpert diff --tree`.
pub fn extract_span_pairs(profile: &proto::Profile) -> HashMap<(Option<String>, String), PairAcc> {
    let span_id_key = string_index(profile, "span_id");
    let span_name_key = string_index(profile, "span_name");
    let span_parent_id_key = string_index(profile, "span_parent_id");
    let rate = profile_rate_bytes(profile);

    let mut id_to_name: HashMap<i64, String> = HashMap::new();
    for sample in &profile.sample {
        let id = span_id_key.and_then(|k| label_num(sample, k));
        let name = span_name_key.and_then(|k| label_str(sample, k, profile));
        if let (Some(id), Some(name)) = (id, name) {
            id_to_name.entry(id).or_insert_with(|| name.to_string());
        }
    }

    let mut by_pair: HashMap<(Option<String>, String), PairAcc> = HashMap::new();
    for sample in &profile.sample {
        let name = span_name_key
            .and_then(|k| label_str(sample, k, profile))
            .map(|s| s.to_string())
            .unwrap_or_else(|| "(no span)".to_string());
        let parent_name = span_parent_id_key
            .and_then(|k| label_num(sample, k))
            .and_then(|pid| id_to_name.get(&pid).cloned());

        let count = sample.value.first().copied().unwrap_or(0).max(0) as u64;
        let bytes = sample.value.get(1).copied().unwrap_or(0).max(0) as u64;
        let var = bucket_variance(count, bytes, rate);

        let acc = by_pair.entry((parent_name, name)).or_default();
        acc.samples = acc.samples.saturating_add(count);
        acc.bytes_total = acc.bytes_total.saturating_add(bytes);
        acc.variance += var;
    }

    // Group unresolved `<unknown:...>` parents that share the exact same set
    // of child span names.
    let unknown_prefix = "<unknown:";
    let mut unknown_children: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (parent, child) in by_pair.keys() {
        if let Some(p) = parent {
            if p.starts_with(unknown_prefix) {
                unknown_children
                    .entry(p.clone())
                    .or_default()
                    .insert(child.clone());
            }
        }
    }

    let mut children_to_unknowns: HashMap<BTreeSet<String>, Vec<String>> = HashMap::new();
    for (unknown_name, children) in unknown_children {
        children_to_unknowns
            .entry(children)
            .or_default()
            .push(unknown_name);
    }

    let mut rename: HashMap<String, String> = HashMap::new();
    for (children, unknowns) in children_to_unknowns {
        if unknowns.len() > 1 {
            let label = format!("({} unknown parents → {children:?})", unknowns.len());
            for unknown in unknowns {
                rename.insert(unknown, label.clone());
            }
        }
    }

    if !rename.is_empty() {
        let old = std::mem::take(&mut by_pair);
        for ((parent, name), acc) in old {
            let new_parent = parent.map(|p| rename.get(&p).cloned().unwrap_or(p));
            let new_name = rename.get(&name).cloned().unwrap_or(name);
            let entry = by_pair.entry((new_parent, new_name)).or_default();
            entry.samples = entry.samples.saturating_add(acc.samples);
            entry.bytes_total = entry.bytes_total.saturating_add(acc.bytes_total);
            entry.variance += acc.variance;
        }
    }

    by_pair
}

pub fn build_tree(profile: &proto::Profile) -> Vec<TreeNode> {
    let by_pair = extract_span_pairs(profile);
    let mut by_parent: HashMap<Option<String>, Vec<(String, PairAcc)>> = HashMap::new();
    for ((parent_name, name), acc) in by_pair {
        by_parent.entry(parent_name).or_default().push((name, acc));
    }

    let mut visiting = HashSet::new();
    build_subtree(None, &by_parent, &mut visiting)
}

fn build_subtree(
    parent_name: Option<&str>,
    by_parent: &HashMap<Option<String>, Vec<(String, PairAcc)>>,
    visiting: &mut HashSet<String>,
) -> Vec<TreeNode> {
    let key = parent_name.map(|s| s.to_string());
    let Some(children) = by_parent.get(&key) else {
        return Vec::new();
    };
    let mut nodes: Vec<TreeNode> = children
        .iter()
        .map(|(name, acc)| {
            // Cycle guard: recursive spans (e.g. `eval -> eval` or `A -> B -> A`)
            // must not recurse infinitely and stack-overflow the CLI.
            let sub_children = if visiting.insert(name.clone()) {
                let c = build_subtree(Some(name), by_parent, visiting);
                visiting.remove(name);
                c
            } else {
                Vec::new()
            };
            TreeNode {
                name: name.clone(),
                samples: acc.samples,
                bytes_total: acc.bytes_total,
                children: sub_children,
            }
        })
        .collect();
    nodes.sort_by_key(|n| std::cmp::Reverse(subtree_bytes(n)));
    nodes
}

// ---- profile merging (`culpert merge`) ---------------------------------

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum MergeMode {
    /// Sum samples and bytes across all input profiles (e.g. combining test
    /// shards into one full-suite profile).
    Sum,
    /// Arithmetic mean of samples and bytes per `(span, parent, callsite)`
    /// across runs (produces a noise-smoothed baseline profile).
    Mean,
    /// Per-bucket median across runs (robust against single-run outlier spikes).
    Median,
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct FrameKey {
    name: String,
    filename: String,
    lineno: i64,
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct MergeBucketKey {
    span_name: Option<String>,
    parent_name: Option<String>,
    frames: Vec<FrameKey>,
}

/// Merge multiple `.pb.gz` profiles into a single gzipped `.pb.gz` buffer.
pub fn merge_profiles_gzipped(
    profiles: &[proto::Profile],
    mode: MergeMode,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use prost::Message;
    use std::io::Write;

    if profiles.is_empty() {
        return Err("at least one profile is required to merge".into());
    }

    let n = profiles.len();
    let rate_bytes = profile_rate_bytes(&profiles[0]);

    // Collect per-bucket vectors of (samples, bytes) across all inputs.
    // Index `i` holds the value from profile `i` (0 if absent in that profile).
    let mut buckets: HashMap<MergeBucketKey, Vec<(u64, u64)>> = HashMap::new();
    let mut parent_edges: HashSet<(String, Option<String>)> = HashSet::new();

    for (idx, profile) in profiles.iter().enumerate() {
        let span_id_key = string_index(profile, "span_id");
        let span_name_key = string_index(profile, "span_name");
        let span_parent_id_key = string_index(profile, "span_parent_id");

        let mut id_to_name: HashMap<i64, String> = HashMap::new();
        for sample in &profile.sample {
            let id = span_id_key.and_then(|k| label_num(sample, k));
            let name = span_name_key.and_then(|k| label_str(sample, k, profile));
            if let (Some(id), Some(name)) = (id, name) {
                id_to_name.entry(id).or_insert_with(|| name.to_string());
            }
        }

        let loc_by_id: HashMap<u64, &proto::Location> =
            profile.location.iter().map(|l| (l.id, l)).collect();
        let func_by_id: HashMap<u64, &proto::Function> =
            profile.function.iter().map(|f| (f.id, f)).collect();

        for sample in &profile.sample {
            let count = sample.value.first().copied().unwrap_or(0).max(0) as u64;
            let bytes = sample.value.get(1).copied().unwrap_or(0).max(0) as u64;
            let span_name = span_name_key
                .and_then(|k| label_str(sample, k, profile))
                .map(|s| s.to_string());
            let parent_name = span_parent_id_key
                .and_then(|k| label_num(sample, k))
                .and_then(|pid| id_to_name.get(&pid).cloned());

            if let Some(ref sn) = span_name {
                parent_edges.insert((sn.clone(), parent_name.clone()));
            }
            if count == 0 && bytes == 0 {
                continue;
            }

            let frames: Vec<FrameKey> = sample
                .location_id
                .iter()
                .filter_map(|loc_id| {
                    let loc = loc_by_id.get(loc_id)?;
                    let line = loc.line.first()?;
                    let func = func_by_id.get(&line.function_id)?;
                    let name = profile
                        .string_table
                        .get(func.name as usize)
                        .cloned()
                        .unwrap_or_default();
                    let filename = profile
                        .string_table
                        .get(func.filename as usize)
                        .cloned()
                        .unwrap_or_default();
                    Some(FrameKey {
                        name,
                        filename,
                        lineno: line.line,
                    })
                })
                .collect();

            let key = MergeBucketKey {
                span_name,
                parent_name,
                frames,
            };
            let series = buckets.entry(key).or_insert_with(|| vec![(0, 0); n]);
            series[idx].0 = series[idx].0.saturating_add(count);
            series[idx].1 = series[idx].1.saturating_add(bytes);
        }
    }

    // Build canonical merged proto::Profile.
    let mut string_table = vec![String::new()];
    let mut str_idx: HashMap<String, i64> = HashMap::new();
    str_idx.insert(String::new(), 0);
    let mut intern = |s: &str| -> i64 {
        if let Some(&i) = str_idx.get(s) {
            return i;
        }
        let i = string_table.len() as i64;
        string_table.push(s.to_owned());
        str_idx.insert(s.to_owned(), i);
        i
    };

    let sample_type = vec![
        proto::ValueType {
            r#type: intern("allocations"),
            unit: intern("count"),
        },
        proto::ValueType {
            r#type: intern("space"),
            unit: intern("bytes"),
        },
    ];
    let period_type = proto::ValueType {
        r#type: intern("space"),
        unit: intern("bytes"),
    };
    let span_id_key = intern("span_id");
    let span_name_key = intern("span_name");
    let span_parent_id_key = intern("span_parent_id");

    // Assign deterministic synthetic span_ids by span name.
    let mut all_span_names: BTreeSet<String> = BTreeSet::new();
    for (s, p) in &parent_edges {
        all_span_names.insert(s.clone());
        if let Some(p) = p {
            all_span_names.insert(p.clone());
        }
    }
    let name_to_id: HashMap<String, i64> = all_span_names
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), (i + 1) as i64))
        .collect();

    let mut funcs: HashMap<(String, String), u64> = HashMap::new();
    let mut functions: Vec<proto::Function> = Vec::new();
    let mut locs: HashMap<FrameKey, u64> = HashMap::new();
    let mut locations: Vec<proto::Location> = Vec::new();
    let mut samples: Vec<proto::Sample> = Vec::new();
    let mut emitted_spans: HashSet<String> = HashSet::new();

    for (key, series) in buckets {
        let (merged_count, merged_bytes) = combine_series(&series, mode);
        if merged_count == 0 && merged_bytes == 0 {
            continue;
        }

        let mut location_ids = Vec::with_capacity(key.frames.len());
        for frame in key.frames {
            let loc_id = if let Some(&id) = locs.get(&frame) {
                id
            } else {
                let func_id =
                    if let Some(&fid) = funcs.get(&(frame.name.clone(), frame.filename.clone())) {
                        fid
                    } else {
                        let fid = (functions.len() + 1) as u64;
                        let name_i = intern(&frame.name);
                        let file_i = intern(&frame.filename);
                        functions.push(proto::Function {
                            id: fid,
                            name: name_i,
                            system_name: name_i,
                            filename: file_i,
                            start_line: 0,
                        });
                        funcs.insert((frame.name.clone(), frame.filename.clone()), fid);
                        fid
                    };
                let lid = (locations.len() + 1) as u64;
                locations.push(proto::Location {
                    id: lid,
                    mapping_id: 1,
                    address: lid,
                    line: vec![proto::Line {
                        function_id: func_id,
                        line: frame.lineno,
                        column: 0,
                    }],
                    is_folded: false,
                });
                locs.insert(frame, lid);
                lid
            };
            location_ids.push(loc_id);
        }

        let mut labels = Vec::new();
        if let Some(ref sn) = key.span_name {
            emitted_spans.insert(sn.clone());
            if let Some(&sid) = name_to_id.get(sn) {
                labels.push(proto::Label {
                    key: span_id_key,
                    str: 0,
                    num: sid,
                    num_unit: 0,
                });
            }
            labels.push(proto::Label {
                key: span_name_key,
                str: intern(sn),
                num: 0,
                num_unit: 0,
            });
            if let Some(ref parent_name) = key.parent_name {
                if let Some(&pid) = name_to_id.get(parent_name) {
                    labels.push(proto::Label {
                        key: span_parent_id_key,
                        str: 0,
                        num: pid,
                        num_unit: 0,
                    });
                }
            }
        }

        samples.push(proto::Sample {
            location_id: location_ids,
            value: vec![merged_count as i64, merged_bytes as i64],
            label: labels,
        });
    }

    // Emit zero-value synthetic samples for parent-only spans so hierarchy stays intact.
    for (sn, parent_opt) in parent_edges {
        if emitted_spans.contains(&sn) {
            continue;
        }
        let mut labels = Vec::new();
        if let Some(&sid) = name_to_id.get(&sn) {
            labels.push(proto::Label {
                key: span_id_key,
                str: 0,
                num: sid,
                num_unit: 0,
            });
        }
        labels.push(proto::Label {
            key: span_name_key,
            str: intern(&sn),
            num: 0,
            num_unit: 0,
        });
        if let Some(ref parent_name) = parent_opt {
            if let Some(&pid) = name_to_id.get(parent_name) {
                labels.push(proto::Label {
                    key: span_parent_id_key,
                    str: 0,
                    num: pid,
                    num_unit: 0,
                });
            }
        }
        samples.push(proto::Sample {
            location_id: vec![],
            value: vec![0, 0],
            label: labels,
        });
    }

    let merged_mode_str = match mode {
        MergeMode::Sum => "sum",
        MergeMode::Mean => "mean",
        MergeMode::Median => "median",
    };
    let comment = vec![
        intern(&format!("merged_profiles={n}")),
        intern(&format!("merge_mode={merged_mode_str}")),
    ];

    let mapping = proto::Mapping {
        id: 1,
        memory_start: 0,
        memory_limit: u64::MAX,
        file_offset: 0,
        filename: 0,
        build_id: 0,
        has_functions: true,
        has_filenames: true,
        has_line_numbers: true,
        has_inline_frames: false,
    };

    let merged = proto::Profile {
        sample_type,
        sample: samples,
        mapping: vec![mapping],
        location: locations,
        function: functions,
        string_table,
        drop_frames: 0,
        keep_frames: 0,
        time_nanos: profiles[0].time_nanos,
        duration_nanos: profiles
            .iter()
            .map(|p| p.duration_nanos.max(0))
            .sum::<i64>(),
        period_type: Some(period_type),
        period: rate_bytes as i64,
        comment,
        default_sample_type: 0,
    };

    let raw = merged.encode_to_vec();
    let mut gz = GzEncoder::new(Vec::with_capacity(raw.len() / 4), Compression::default());
    gz.write_all(&raw)?;
    Ok(gz.finish()?)
}

fn combine_series(series: &[(u64, u64)], mode: MergeMode) -> (u64, u64) {
    let n = series.len() as u128;
    match mode {
        MergeMode::Sum => {
            let c = series.iter().fold(0u64, |a, &(x, _)| a.saturating_add(x));
            let b = series.iter().fold(0u64, |a, &(_, y)| a.saturating_add(y));
            (c, b)
        }
        MergeMode::Mean => {
            let c: u128 = series.iter().map(|&(x, _)| x as u128).sum();
            let b: u128 = series.iter().map(|&(_, y)| y as u128).sum();
            (((c + n / 2) / n) as u64, ((b + n / 2) / n) as u64)
        }
        MergeMode::Median => {
            let mut cs: Vec<u64> = series.iter().map(|&(x, _)| x).collect();
            let mut bs: Vec<u64> = series.iter().map(|&(_, y)| y).collect();
            cs.sort_unstable();
            bs.sort_unstable();
            let med = |v: &[u64]| -> u64 {
                if v.len().is_multiple_of(2) {
                    let m = v.len() / 2;
                    ((v[m - 1] as u128 + v[m] as u128) / 2) as u64
                } else {
                    v[v.len() / 2]
                }
            };
            (med(&cs), med(&bs))
        }
    }
}
