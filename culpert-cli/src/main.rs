//! culpert-cli — `culpert report`, `culpert diff`, `culpert info`,
//! `culpert merge`, `culpert upload`, and `culpert pull`.

mod archive;
mod bytes;
mod diff;
mod policy;
mod profile;
mod report;
mod stats;

use bytes::parse_byte_size;
use clap::{Parser, Subcommand};
use diff::{run_diff, DiffFormat, DiffOptions};
use profile::{load_profile, merge_profiles_gzipped, CallsiteFilter, MergeMode};
use report::{run_callsites, run_info, run_top_spans, run_tree, InfoFormat, ReportFormat};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "culpert",
    version,
    about = "Per-span heap allocation profiler CLI for local analysis and CI regression detection."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pretty-print (or emit JSON for) a culpert pprof profile.
    Report {
        /// Path to the .pb.gz profile file.
        file: PathBuf,

        /// Filter to a specific span_name and show top callsites within it.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["no_span", "flat"])]
        span: Option<String>,

        /// Filter to samples that have NO span_name label (i.e. allocations
        /// taken outside any span — tokio runtime, framework internals,
        /// uninstrumented code paths).
        #[arg(long, conflicts_with = "flat")]
        no_span: bool,

        /// Use the flat top-spans table instead of the default hierarchical
        /// tree.
        #[arg(long)]
        flat: bool,

        /// Limit number of rows in the output.
        #[arg(long, default_value = "20")]
        top: usize,

        /// Maximum span-name length in text output (middle-truncated with `...`).
        /// 0 disables truncation.
        #[arg(long, env = "CULPERT_MAX_SPAN_NAME_LEN", default_value = "0")]
        max_span_name_len: usize,

        /// Output format (`text` or `json`).
        #[arg(long, value_enum, default_value = "text")]
        format: ReportFormat,
    },

    /// Compare one or more baseline profiles against a candidate profile and
    /// report regressions, budget violations, callsite culprits, and
    /// statistical confidence. Intended for CI / PR-comment workflows.
    Diff {
        /// "Before" baseline profile (additional baselines can be supplied via
        /// `--baseline` for median + empirical jitter noise modeling).
        before: PathBuf,
        /// "After" candidate profile.
        after: PathBuf,

        /// Additional baseline profile(s) to combine with `before` using
        /// per-span median and empirical MAD jitter (repeatable).
        #[arg(long = "baseline", value_name = "PATH")]
        extra_baselines: Vec<PathBuf>,

        /// Maximum rows to show in each (regressions / improvements) section.
        #[arg(long, default_value = "20")]
        top: usize,

        /// Suppress changes whose absolute delta is smaller than this size
        /// (accepts integer bytes or human units like `64KiB`, `1MiB`).
        /// Combined with `--threshold-pct` via AND.
        #[arg(long, value_parser = parse_byte_size)]
        threshold_bytes: Option<u64>,

        /// Hide spans whose allocated bytes are below this minimum in both
        /// profiles (accepts integer bytes or human units like `20MiB`).
        /// 0 disables this filter.
        #[arg(long, env = "CULPERT_MIN_SPAN_BYTES", value_parser = parse_byte_size)]
        min_span_bytes: Option<u64>,

        /// Suppress changes whose absolute relative delta is smaller than this
        /// percent. Combined with `--threshold-bytes` via AND.
        #[arg(long)]
        threshold_pct: Option<f64>,

        /// Minimum statistical significance (z-score, in standard errors σ)
        /// required for a change to classify as a regression/improvement.
        /// For example, `2.0` (~95% CI) or `3.0` (~99.7% CI) filters out
        /// Monte-Carlo sampling noise automatically. 0 disables the gate.
        #[arg(long, env = "CULPERT_MIN_Z")]
        min_z: Option<f64>,

        /// Fail with an error if the candidate profile's total bytes fall below
        /// this floor (catches broken/incomplete CI captures before diffing).
        #[arg(long, env = "CULPERT_MIN_PROFILE_BYTES", value_parser = parse_byte_size)]
        min_profile_bytes: Option<u64>,

        /// Policy file (`culpert.toml` or `.json`) specifying per-span gates,
        /// glob ignores, and hard absolute allocation budgets.
        #[arg(long, env = "CULPERT_POLICY", value_name = "PATH")]
        policy: Option<PathBuf>,

        /// Glob pattern of span names to ignore (repeatable, e.g.
        /// `--ignore '(no span)' --ignore 'telemetry::*'`).
        #[arg(long = "ignore", value_name = "GLOB")]
        ignore_patterns: Vec<String>,

        /// Maximum number of top callsite culprits to show per regressed span
        /// (0 disables automatic callsite drill-down).
        #[arg(long, default_value = "5")]
        callsites: usize,

        /// Maximum span-name length in text/markdown tables (middle-truncated
        /// with `...`). 0 disables truncation.
        #[arg(long, env = "CULPERT_MAX_SPAN_NAME_LEN", default_value = "0")]
        max_span_name_len: usize,

        /// Output format (`text`, `markdown`, or `json`).
        #[arg(long, value_enum, default_value = "text")]
        format: DiffFormat,

        /// Also write structured JSON diff output to this file in the same
        /// pass (avoids invoking `culpert diff` multiple times in CI).
        #[arg(long, value_name = "PATH")]
        write_json: Option<PathBuf>,

        /// Also write Markdown diff output to this file in the same pass.
        #[arg(long, value_name = "PATH")]
        write_markdown: Option<PathBuf>,

        /// Exit with code 0 even when regressions are found.
        #[arg(long)]
        no_fail: bool,

        /// Show regressions nested under their parent span, using the same
        /// tree layout as `culpert report`. Applies to `--format text` and
        /// `--format markdown`; `--format json` is always flat.
        #[arg(long)]
        tree: bool,
    },

    /// Print embedded metadata + capture diagnostics of a culpert profile.
    Info {
        /// Path to the .pb.gz profile file.
        file: PathBuf,

        /// Output format (`text` or `json`).
        #[arg(long, value_enum, default_value = "text")]
        format: InfoFormat,

        /// Exit 1 if the profile's total estimated bytes are below this floor
        /// (accepts integer bytes or human units like `20MiB`).
        #[arg(long, env = "CULPERT_MIN_PROFILE_BYTES", value_parser = parse_byte_size, default_value = "0")]
        min_profile_bytes: u64,
    },

    /// Merge multiple `.pb.gz` profiles into a single profile (sum shards,
    /// or average/median runs into a smoothed baseline).
    Merge {
        /// Input `.pb.gz` profile files (at least one).
        #[arg(required = true)]
        files: Vec<PathBuf>,

        /// Output `.pb.gz` path.
        #[arg(short = 'o', long, value_name = "PATH")]
        output: PathBuf,

        /// How to combine matching `(span, callsite)` buckets:
        /// `sum` (combine test shards), `mean`, or `median` (smoothed baseline).
        #[arg(long, value_enum, default_value = "mean")]
        mode: MergeMode,
    },

    /// Upload a profile to a culpert-archive instance, keyed by commit SHA.
    Upload {
        /// Path to the .pb.gz profile to upload.
        file: PathBuf,

        /// culpert-archive base URL, e.g. https://culpert-archive.example.workers.dev
        #[arg(long, env = "CULPERT_ARCHIVE")]
        endpoint: String,

        /// Bearer token (the `AUTH_TOKEN` secret set on the archive).
        #[arg(long, env = "CULPERT_TOKEN")]
        token: String,

        /// Project identifier for multi-tenant archive deployments. Omit for
        /// single-tenant archives serving `/v1/profiles/...`.
        #[arg(long, env = "CULPERT_PROJECT")]
        project: Option<String>,

        /// Commit SHA to key this upload by.
        #[arg(long, value_name = "SHA", env = "GITHUB_SHA")]
        commit_sha: String,

        /// Branch the profile was captured on.
        #[arg(long, value_name = "NAME", env = "GITHUB_REF_NAME")]
        branch: Option<String>,

        /// Cloudflare Access service-token Client ID.
        #[cfg(feature = "cloudflare-access")]
        #[arg(
            long,
            env = "CF_ACCESS_CLIENT_ID",
            requires = "cf_access_client_secret"
        )]
        cf_access_client_id: Option<String>,

        /// Cloudflare Access service-token Client Secret.
        #[cfg(feature = "cloudflare-access")]
        #[arg(
            long,
            env = "CF_ACCESS_CLIENT_SECRET",
            requires = "cf_access_client_id"
        )]
        cf_access_client_secret: Option<String>,
    },

    /// Pull a profile from a culpert-archive instance, either by exact
    /// commit SHA or by "latest on branch".
    Pull {
        /// culpert-archive base URL.
        #[arg(long, env = "CULPERT_ARCHIVE")]
        endpoint: String,

        /// Bearer token.
        #[arg(long, env = "CULPERT_TOKEN")]
        token: String,

        /// Project identifier for multi-tenant archive deployments. Omit for
        /// single-tenant archives serving `/v1/profiles/...`.
        #[arg(long, env = "CULPERT_PROJECT")]
        project: Option<String>,

        /// Pull by exact commit SHA. Mutually exclusive with `--latest-of`.
        #[arg(long, value_name = "SHA", conflicts_with = "latest_of")]
        sha: Option<String>,

        /// Pull the latest profile on the named branch.
        #[arg(long, value_name = "BRANCH")]
        latest_of: Option<String>,

        /// Write the body to this path (stdout if omitted).
        #[arg(short = 'o', long, value_name = "PATH")]
        output: Option<PathBuf>,

        /// Treat HTTP 404 as success (writing nothing).
        #[arg(long)]
        allow_missing: bool,

        /// Cloudflare Access service-token Client ID.
        #[cfg(feature = "cloudflare-access")]
        #[arg(
            long,
            env = "CF_ACCESS_CLIENT_ID",
            requires = "cf_access_client_secret"
        )]
        cf_access_client_id: Option<String>,

        /// Cloudflare Access service-token Client Secret.
        #[cfg(feature = "cloudflare-access")]
        #[arg(
            long,
            env = "CF_ACCESS_CLIENT_SECRET",
            requires = "cf_access_client_id"
        )]
        cf_access_client_secret: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    let res: Result<i32, Box<dyn std::error::Error>> = match cli.cmd {
        Cmd::Report {
            file,
            span,
            no_span,
            flat,
            top,
            max_span_name_len,
            format,
        } => {
            if let Some(name) = span {
                run_callsites(&file, CallsiteFilter::WithSpan(name), top, format).map(|()| 0)
            } else if no_span {
                run_callsites(&file, CallsiteFilter::NoSpan, top, format).map(|()| 0)
            } else if flat {
                run_top_spans(&file, top, max_span_name_len, format).map(|()| 0)
            } else {
                run_tree(&file, top, max_span_name_len, format).map(|()| 0)
            }
        }
        Cmd::Diff {
            before,
            after,
            extra_baselines,
            top,
            threshold_bytes,
            threshold_pct,
            min_span_bytes,
            min_z,
            min_profile_bytes,
            policy,
            ignore_patterns,
            callsites,
            max_span_name_len,
            format,
            write_json,
            write_markdown,
            no_fail,
            tree,
        } => {
            let mut baseline_paths = vec![before];
            baseline_paths.extend(extra_baselines);

            run_diff(DiffOptions {
                baseline_paths,
                after_path: after,
                top,
                threshold_bytes: threshold_bytes.unwrap_or(4096),
                threshold_bytes_explicit: threshold_bytes.is_some(),
                threshold_pct: threshold_pct.unwrap_or(5.0),
                threshold_pct_explicit: threshold_pct.is_some(),
                min_span_bytes: min_span_bytes.unwrap_or(0),
                min_span_bytes_explicit: min_span_bytes.is_some(),
                min_z: min_z.unwrap_or(0.0),
                min_z_explicit: min_z.is_some(),
                min_profile_bytes: min_profile_bytes.unwrap_or(0),
                min_profile_bytes_explicit: min_profile_bytes.is_some(),
                max_span_name_len,
                callsites,
                ignore_patterns,
                policy_path: policy,
                format,
                tree,
                write_json,
                write_markdown,
            })
            .map(|had_regressions| if had_regressions && !no_fail { 1 } else { 0 })
        }
        Cmd::Info {
            file,
            format,
            min_profile_bytes,
        } => run_info(&file, format, min_profile_bytes),
        Cmd::Merge {
            files,
            output,
            mode,
        } => run_merge(&files, &output, mode).map(|()| 0),
        Cmd::Upload {
            file,
            endpoint,
            token,
            project,
            commit_sha,
            branch,
            #[cfg(feature = "cloudflare-access")]
            cf_access_client_id,
            #[cfg(feature = "cloudflare-access")]
            cf_access_client_secret,
        } => {
            let cf_access = build_cf_access(
                #[cfg(feature = "cloudflare-access")]
                cf_access_client_id,
                #[cfg(feature = "cloudflare-access")]
                cf_access_client_secret,
            );
            run_upload(
                &file,
                &endpoint,
                &token,
                project.as_deref(),
                &commit_sha,
                branch.as_deref(),
                cf_access,
            )
            .map(|()| 0)
        }
        Cmd::Pull {
            endpoint,
            token,
            project,
            sha,
            latest_of,
            output,
            allow_missing,
            #[cfg(feature = "cloudflare-access")]
            cf_access_client_id,
            #[cfg(feature = "cloudflare-access")]
            cf_access_client_secret,
        } => {
            let cf_access = build_cf_access(
                #[cfg(feature = "cloudflare-access")]
                cf_access_client_id,
                #[cfg(feature = "cloudflare-access")]
                cf_access_client_secret,
            );
            run_pull(
                &endpoint,
                &token,
                project.as_deref(),
                sha.as_deref(),
                latest_of.as_deref(),
                output.as_ref(),
                allow_missing,
                cf_access,
            )
        }
    };
    match res {
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
        Ok(code) => std::process::exit(code),
    }
}

fn run_merge(
    files: &[PathBuf],
    output: &PathBuf,
    mode: MergeMode,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut profiles = Vec::with_capacity(files.len());
    for f in files {
        profiles.push(load_profile(f)?);
    }
    let bytes = merge_profiles_gzipped(&profiles, mode)?;
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(output, &bytes)?;
    eprintln!(
        "merged {} profile(s) ({mode:?}) -> {} ({} bytes)",
        files.len(),
        output.display(),
        bytes.len()
    );
    Ok(())
}

// ---- archive integration -----------------------------------------------

fn build_cf_access(
    #[cfg(feature = "cloudflare-access")] client_id: Option<String>,
    #[cfg(feature = "cloudflare-access")] client_secret: Option<String>,
) -> Option<archive::CfAccess> {
    #[cfg(feature = "cloudflare-access")]
    {
        match (client_id, client_secret) {
            (Some(client_id), Some(client_secret)) => Some(archive::CfAccess {
                client_id,
                client_secret,
            }),
            _ => None,
        }
    }
    #[cfg(not(feature = "cloudflare-access"))]
    {
        None
    }
}

fn run_upload(
    file: &PathBuf,
    endpoint: &str,
    token: &str,
    project: Option<&str>,
    commit_sha: &str,
    branch: Option<&str>,
    cf_access: Option<archive::CfAccess>,
) -> Result<(), Box<dyn std::error::Error>> {
    let ep = archive::Endpoint {
        url: endpoint.to_string(),
        token: token.to_string(),
        project: project.map(ToOwned::to_owned),
        cf_access,
    };
    let response = archive::upload(&ep, file, commit_sha, branch)?;
    println!("{response}");
    eprintln!(
        "uploaded {} as commit {commit_sha}{}",
        file.display(),
        match branch {
            Some(b) => format!(" on branch {b}"),
            None => String::new(),
        }
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_pull(
    endpoint: &str,
    token: &str,
    project: Option<&str>,
    sha: Option<&str>,
    latest_of: Option<&str>,
    output: Option<&PathBuf>,
    allow_missing: bool,
    cf_access: Option<archive::CfAccess>,
) -> Result<i32, Box<dyn std::error::Error>> {
    let target = match (sha, latest_of) {
        (Some(s), None) => archive::PullTarget::BySha(s.to_string()),
        (None, Some(b)) => archive::PullTarget::LatestOf(b.to_string()),
        (Some(_), Some(_)) => {
            return Err("pass only one of --sha or --latest-of".into());
        }
        (None, None) => {
            return Err("pass one of --sha or --latest-of".into());
        }
    };

    let ep = archive::Endpoint {
        url: endpoint.to_string(),
        token: token.to_string(),
        project: project.map(ToOwned::to_owned),
        cf_access,
    };
    let found = archive::pull(&ep, &target, output, allow_missing)?;
    if !found {
        return Ok(0);
    }
    if let Some(path) = output {
        eprintln!("pulled to {}", path.display());
    }
    Ok(0)
}
