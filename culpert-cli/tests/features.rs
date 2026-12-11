//! Integration tests for culpert-cli's CI regression features:
//! - Cycle-safe tree building (`report` and `diff --tree`)
//! - Statistical noise gating (`--min-z`) and exact-mode diffing
//! - Multi-baseline median + MAD empirical jitter filtering (`--baseline`)
//! - Cross-rate diffing (`rate=64KiB` vs `rate=0`)
//! - Policy file (`--policy culpert.toml`): glob ignores, per-span overrides,
//!   hard `max_bytes` / `max_total_bytes` budgets, `min_profile_bytes`
//! - Callsite culprit drill-down inside regressed spans
//! - Single-pass multi-output (`--write-json`, `--write-markdown`) +
//!   `--max-span-name-len` with UTF-8
//! - `culpert info --format json` & `--min-profile-bytes` & dropped-sample warning
//! - `culpert report --format json`
//! - `culpert merge` (`sum`, `mean`, `median`)

use culpert::span::{SpanId, SpanMetadata};
use culpert::{Config, Frame, Profile, ProfileEntry};
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::process::Command;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn sid(n: u64) -> SpanId {
    NonZeroU64::new(n).unwrap()
}

fn encode_profile(profile: &Profile) -> Vec<u8> {
    culpert::pprof::encode_gzipped(profile).unwrap()
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_culpert"))
        .args(args)
        .env_remove("CULPERT_MIN_SPAN_BYTES")
        .env_remove("CULPERT_MIN_Z")
        .env_remove("CULPERT_MIN_PROFILE_BYTES")
        .env_remove("CULPERT_POLICY")
        .env_remove("CULPERT_MAX_SPAN_NAME_LEN")
        .output()
        .expect("failed to execute culpert binary")
}

#[test]
fn cycle_safe_tree_report_and_diff() {
    // Construct a profile with both direct self-recursion (`eval -> eval`) and
    // mutual recursion (`alpha -> beta -> alpha`). Previously this caused an
    // infinite recursion / stack overflow in `build_subtree` and `build_diff_subtree`.
    let mut spans = HashMap::new();
    spans.insert(
        sid(1),
        SpanMetadata {
            name: "root".into(),
            parent: None,
        },
    );
    spans.insert(
        sid(2),
        SpanMetadata {
            name: "eval".into(),
            parent: Some(sid(1)),
        },
    );
    spans.insert(
        sid(3),
        SpanMetadata {
            name: "eval".into(),
            parent: Some(sid(2)),
        },
    );
    spans.insert(
        sid(4),
        SpanMetadata {
            name: "alpha".into(),
            parent: Some(sid(1)),
        },
    );
    spans.insert(
        sid(5),
        SpanMetadata {
            name: "beta".into(),
            parent: Some(sid(4)),
        },
    );
    spans.insert(
        sid(6),
        SpanMetadata {
            name: "alpha".into(),
            parent: Some(sid(5)),
        },
    );

    let profile = Profile {
        entries: vec![
            ProfileEntry {
                span: Some(sid(3)),
                frames: vec![],
                bytes_total: 256 * KIB,
                samples: 4,
            },
            ProfileEntry {
                span: Some(sid(6)),
                frames: vec![],
                bytes_total: 512 * KIB,
                samples: 8,
            },
        ],
        spans,
        config: Config::default().with_rate_bytes(64 * KIB),
        ..Default::default()
    };

    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("cyclic.pb.gz");
    std::fs::write(&p, encode_profile(&profile)).unwrap();

    let out = run_cli(&["report", p.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("eval"), "{stdout}");
    assert!(stdout.contains("alpha"), "{stdout}");

    let diff_out = run_cli(&[
        "diff",
        "--tree",
        "--no-fail",
        p.to_str().unwrap(),
        p.to_str().unwrap(),
    ]);
    assert!(
        diff_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
}

#[test]
fn min_z_filters_sampling_noise_and_passes_real_regressions() {
    let make = |bytes: u64, samples: u64, rate: u64| {
        let mut spans = HashMap::new();
        spans.insert(
            sid(1),
            SpanMetadata {
                name: "hot_path".into(),
                parent: None,
            },
        );
        encode_profile(&Profile {
            entries: vec![ProfileEntry {
                span: Some(sid(1)),
                frames: vec![],
                bytes_total: bytes,
                samples,
            }],
            spans,
            config: Config::default().with_rate_bytes(rate),
            ..Default::default()
        })
    };

    let dir = tempfile::tempdir().unwrap();
    let before = dir.path().join("before.pb.gz");
    let noisy_after = dir.path().join("noisy.pb.gz");
    let real_after = dir.path().join("real.pb.gz");

    // Rate 64 KiB, before = 1 MiB (16 samples): SE(diff) ≈ 362 KiB.
    // +256 KiB (+25%) is only ~0.7σ -> pure sampling noise!
    // +2 MiB (+200%) is ~4.5σ -> real regression!
    std::fs::write(&before, make(MIB, 16, 64 * KIB)).unwrap();
    std::fs::write(&noisy_after, make(MIB + 256 * KIB, 20, 64 * KIB)).unwrap();
    std::fs::write(&real_after, make(3 * MIB, 48, 64 * KIB)).unwrap();

    let noisy = run_cli(&[
        "diff",
        "--min-z",
        "2.0",
        "--format",
        "json",
        before.to_str().unwrap(),
        noisy_after.to_str().unwrap(),
    ]);
    assert_eq!(
        noisy.status.code(),
        Some(0),
        "noisy 0.7σ swing should be suppressed"
    );
    let noisy_json: serde_json::Value = serde_json::from_slice(&noisy.stdout).unwrap();
    assert_eq!(noisy_json["summary"]["had_regressions"], false);
    assert_eq!(noisy_json["rows"][0]["kind"], "quiet");

    let real = run_cli(&[
        "diff",
        "--min-z",
        "2.0",
        "--format",
        "json",
        before.to_str().unwrap(),
        real_after.to_str().unwrap(),
    ]);
    assert_eq!(
        real.status.code(),
        Some(1),
        "real 4.5σ regression should fail"
    );
    let real_json: serde_json::Value = serde_json::from_slice(&real.stdout).unwrap();
    assert_eq!(real_json["summary"]["had_regressions"], true);
    assert_eq!(real_json["rows"][0]["kind"], "regression");

    // Cross-rate diff: sampled baseline (64 KiB) vs exact candidate (rate=0) succeeds!
    let exact_after = dir.path().join("exact.pb.gz");
    std::fs::write(&exact_after, make(3 * MIB, 1000, 0)).unwrap();
    let cross = run_cli(&[
        "diff",
        "--min-z",
        "2.0",
        "--format",
        "json",
        before.to_str().unwrap(),
        exact_after.to_str().unwrap(),
    ]);
    assert_eq!(cross.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&cross.stderr).contains("sample rates differ"));
}

#[test]
fn multi_baseline_learns_empirical_jitter() {
    let make_exact = |bytes: u64| {
        let mut spans = HashMap::new();
        spans.insert(
            sid(1),
            SpanMetadata {
                name: "e2e_request_flow".into(),
                parent: None,
            },
        );
        encode_profile(&Profile {
            entries: vec![ProfileEntry {
                span: Some(sid(1)),
                frames: vec![],
                bytes_total: bytes,
                samples: 100,
            }],
            spans,
            config: Config::exact(),
            ..Default::default()
        })
    };

    let dir = tempfile::tempdir().unwrap();
    let b1 = dir.path().join("b1.pb.gz");
    let b2 = dir.path().join("b2.pb.gz");
    let b3 = dir.path().join("b3.pb.gz");
    let jitter_candidate = dir.path().join("jitter.pb.gz");
    let real_regression = dir.path().join("regress.pb.gz");

    // Historical baselines wobble between 10M, 11M, 12M (median 11M, MAD 1M -> std ~1.48M).
    std::fs::write(&b1, make_exact(10 * MIB)).unwrap();
    std::fs::write(&b2, make_exact(11 * MIB)).unwrap();
    std::fs::write(&b3, make_exact(12 * MIB)).unwrap();
    // 12 MiB (+9.1% vs median) is right inside normal run-to-run jitter (<1σ)!
    std::fs::write(&jitter_candidate, make_exact(12 * MIB)).unwrap();
    // 18 MiB (+63.6% vs median) is well above empirical jitter (>3.5σ)!
    std::fs::write(&real_regression, make_exact(18 * MIB)).unwrap();

    let ok = run_cli(&[
        "diff",
        b1.to_str().unwrap(),
        jitter_candidate.to_str().unwrap(),
        "--baseline",
        b2.to_str().unwrap(),
        "--baseline",
        b3.to_str().unwrap(),
        "--min-z",
        "2.0",
        "--format",
        "json",
    ]);
    assert_eq!(ok.status.code(), Some(0));
    let j: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(j["before"]["baseline_count"], 3);
    assert_eq!(j["before"]["total_bytes"], 11 * MIB);

    let fail = run_cli(&[
        "diff",
        b1.to_str().unwrap(),
        real_regression.to_str().unwrap(),
        "--baseline",
        b2.to_str().unwrap(),
        "--baseline",
        b3.to_str().unwrap(),
        "--min-z",
        "2.0",
    ]);
    assert_eq!(fail.status.code(), Some(1));
}

#[test]
fn policy_file_budgets_ignores_callsite_culprits_and_sidecar_outputs() {
    let make = |hot_a: u64, hot_b: u64, noisy_tel: u64| {
        let mut spans = HashMap::new();
        spans.insert(
            sid(1),
            SpanMetadata {
                name: "handle_request_flow_αβγδεζηθικ".into(),
                parent: None,
            },
        );
        spans.insert(
            sid(2),
            SpanMetadata {
                name: "telemetry::flush_metrics".into(),
                parent: None,
            },
        );
        encode_profile(&Profile {
            entries: vec![
                ProfileEntry {
                    span: Some(sid(1)),
                    frames: vec![Frame {
                        ip: 0x1000,
                        name: Some("my_app::render::encode".into()),
                        filename: Some("src/render.rs".into()),
                        lineno: Some(88),
                    }],
                    bytes_total: hot_a,
                    samples: 100,
                },
                ProfileEntry {
                    span: Some(sid(1)),
                    frames: vec![Frame {
                        ip: 0x2000,
                        name: Some("my_app::parse::headers".into()),
                        filename: Some("src/parse.rs".into()),
                        lineno: Some(12),
                    }],
                    bytes_total: hot_b,
                    samples: 100,
                },
                ProfileEntry {
                    span: Some(sid(2)),
                    frames: vec![],
                    bytes_total: noisy_tel,
                    samples: 50,
                },
            ],
            spans,
            dropped_samples: 7,
            exact_alloc_bytes: hot_a + hot_b + noisy_tel,
            exact_alloc_count: 500,
            exact_dealloc_bytes: hot_b + noisy_tel,
            exact_dealloc_count: 300,
            config: Config::exact(),
            ..Default::default()
        })
    };

    let dir = tempfile::tempdir().unwrap();
    let before = dir.path().join("before.pb.gz");
    let after = dir.path().join("after.pb.gz");
    let policy = dir.path().join("culpert.toml");
    let sidecar_json = dir.path().join("out/diff.json");
    let sidecar_md = dir.path().join("out/diff.md");

    // `hot_a` creeps +2% (from 9.9M to 10.1M), below 10% pct threshold,
    // BUT breaches `max_bytes = "10 MiB"` hard budget!
    // Meanwhile `telemetry::flush_metrics` triples, but is ignored by policy!
    std::fs::write(&before, make(9 * MIB, MIB - 100 * KIB, MIB)).unwrap();
    std::fs::write(&after, make(9 * MIB + 200 * KIB, MIB - 100 * KIB, 5 * MIB)).unwrap();

    std::fs::write(
        &policy,
        r#"
ignore = ["telemetry::*"]

[defaults]
threshold_bytes = "1 MiB"
threshold_pct = 10.0

[[spans]]
match = "handle_request_*"
max_bytes = "10 MiB"
"#,
    )
    .unwrap();

    let out = run_cli(&[
        "diff",
        "--policy",
        policy.to_str().unwrap(),
        "--max-span-name-len",
        "24",
        "--write-json",
        sidecar_json.to_str().unwrap(),
        "--write-markdown",
        sidecar_md.to_str().unwrap(),
        before.to_str().unwrap(),
        after.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Budget Exceeded"), "{stdout}");
    assert!(stdout.contains("my_app::render::encode"), "{stdout}");
    assert!(
        !stdout.contains("my_app::parse::headers"),
        "unchanged callsite should not appear: {stdout}"
    );
    assert!(stdout.contains("WARNING: dropped samples"), "{stdout}");
    assert!(stdout.contains("1 span(s) ignored"), "{stdout}");

    let md = std::fs::read_to_string(&sidecar_md).unwrap();
    assert!(md.contains("Budget Exceeded"), "{md}");
    assert!(md.contains("Top callsite culprits"), "{md}");
    assert!(md.contains("my_app::render::encode"), "{md}");
    assert!(
        md.contains("..."),
        "middle truncation should apply safely to UTF-8 span: {md}"
    );
    assert!(md.contains("Buffer overflow warning"), "{md}");

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sidecar_json).unwrap()).unwrap();
    assert_eq!(json["summary"]["budget_exceeded"], 1);
    assert_eq!(json["summary"]["ignored"], 1);
    assert_eq!(json["after"]["dropped_samples"], 7);
}

#[test]
fn info_json_min_profile_bytes_report_json_and_merge() {
    let make = |bytes: u64| {
        let mut spans = HashMap::new();
        spans.insert(
            sid(1),
            SpanMetadata {
                name: "compile_rule".into(),
                parent: None,
            },
        );
        encode_profile(&Profile {
            entries: vec![ProfileEntry {
                span: Some(sid(1)),
                frames: vec![Frame {
                    ip: 0x3000,
                    name: Some("expr::compile".into()),
                    filename: Some("expr/src/lib.rs".into()),
                    lineno: Some(55),
                }],
                bytes_total: bytes,
                samples: 10,
            }],
            spans,
            duration_nanos: 250_000_000,
            exact_alloc_bytes: bytes,
            exact_alloc_count: 10,
            exact_dealloc_bytes: bytes / 2,
            exact_dealloc_count: 5,
            config: Config::exact(),
            ..Default::default()
        })
    };

    let dir = tempfile::tempdir().unwrap();
    let p1 = dir.path().join("p1.pb.gz");
    let p2 = dir.path().join("p2.pb.gz");
    let merged_sum = dir.path().join("sum.pb.gz");
    let merged_mean = dir.path().join("mean.pb.gz");

    std::fs::write(&p1, make(2 * MIB)).unwrap();
    std::fs::write(&p2, make(4 * MIB)).unwrap();

    // `culpert info --format json`
    let info_ok = run_cli(&["info", "--format", "json", p1.to_str().unwrap()]);
    assert_eq!(info_ok.status.code(), Some(0));
    let info_json: serde_json::Value = serde_json::from_slice(&info_ok.stdout).unwrap();
    assert_eq!(info_json["total_bytes"], 2 * MIB);
    assert_eq!(info_json["rate_bytes"], 0);
    assert_eq!(info_json["net_retained_bytes"], MIB);

    // `culpert info --min-profile-bytes 5MiB` fails with exit 1 on 2 MiB profile.
    let info_fail = run_cli(&["info", "--min-profile-bytes", "5MiB", p1.to_str().unwrap()]);
    assert_eq!(info_fail.status.code(), Some(1));

    // `culpert report --format json`
    let rep_json_out = run_cli(&["report", "--flat", "--format", "json", p1.to_str().unwrap()]);
    assert_eq!(rep_json_out.status.code(), Some(0));
    let rep_json: serde_json::Value = serde_json::from_slice(&rep_json_out.stdout).unwrap();
    assert_eq!(rep_json["view"], "flat");
    assert_eq!(rep_json["spans"][0]["name"], "compile_rule");

    // `culpert merge --mode sum` (2M + 4M = 6M)
    let m_sum = run_cli(&[
        "merge",
        "--mode",
        "sum",
        p1.to_str().unwrap(),
        p2.to_str().unwrap(),
        "-o",
        merged_sum.to_str().unwrap(),
    ]);
    assert!(
        m_sum.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&m_sum.stderr)
    );
    let sum_info = run_cli(&["info", "--format", "json", merged_sum.to_str().unwrap()]);
    let sum_json: serde_json::Value = serde_json::from_slice(&sum_info.stdout).unwrap();
    assert_eq!(sum_json["total_bytes"], 6 * MIB);

    // `culpert merge --mode mean` ((2M + 4M)/2 = 3M)
    let m_mean = run_cli(&[
        "merge",
        "--mode",
        "mean",
        p1.to_str().unwrap(),
        p2.to_str().unwrap(),
        "-o",
        merged_mean.to_str().unwrap(),
    ]);
    assert!(m_mean.status.success());
    let mean_info = run_cli(&["info", "--format", "json", merged_mean.to_str().unwrap()]);
    let mean_json: serde_json::Value = serde_json::from_slice(&mean_info.stdout).unwrap();
    assert_eq!(mean_json["total_bytes"], 3 * MIB);
}
