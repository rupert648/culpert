//! End-to-end test for:
//! - `Config::exact()` (`rate_bytes = 0`, zero sampling noise)
//! - `#[culpert::span_fn]` without an explicit string literal name argument
//! - `culpert::scope::in_scope` with dynamic `String` span names (no `Box::leak`)
//! - Exact process-wide alloc / dealloc / net-retained (leak) counters
//! - Active-span preservation across `culpert::snapshot()`
//! - `ProfilerGuard::write_pprof_on_drop` writing a valid `.pb.gz` on drop

use culpert::{Config, LocalSpanContext, TrackingAllocator};
use std::alloc::System;

#[global_allocator]
static GLOBAL: TrackingAllocator<System> = TrackingAllocator::new(System);

#[culpert::span_fn]
fn allocate_in_auto_named_span() -> Vec<u8> {
    let mut v = Vec::with_capacity(16 * 1024);
    v.resize(16 * 1024, 42);
    std::hint::black_box(v)
}

#[test]
fn exact_mode_auto_named_span_dynamic_scope_and_drop_output() {
    let out_dir = std::env::temp_dir().join(format!("culpert-exact-test-{}", std::process::id()));
    let out_path = out_dir.join("nested").join("on_drop.pb.gz");
    let _ = std::fs::remove_dir_all(&out_dir);

    let guard = culpert::install(
        LocalSpanContext::new(),
        Config::exact()
            .with_stack_depth(16)
            .with_metadata("suite", "exact_mode"),
    )
    .write_pprof_on_drop(&out_path);

    // 1. Auto-named #[culpert::span_fn] + leaked retention check.
    let retained = allocate_in_auto_named_span();

    // 2. Dynamic String span name via `in_scope` — zero Box::leak required!
    let dynamic_label = format!("dynamic_rule_{}", 7);
    culpert::scope::in_scope(dynamic_label.clone(), || {
        let ephemeral = vec![1u8; 8 * 1024];
        std::hint::black_box(&ephemeral);
    });

    // 3. Hold an active parent scope across `snapshot()` to verify it does
    //    not turn into `<unknown:ID>` on the following snapshot.
    let _long_lived = culpert::scope::enter("long_lived_parent");
    let _first_chunk = vec![2u8; 4 * 1024];

    let snap1 = culpert::snapshot();
    assert_eq!(snap1.config.rate_bytes, 0);
    assert!(snap1.exact_alloc_bytes >= 28 * 1024);
    assert!(snap1.exact_alloc_count >= 3);
    assert!(snap1.exact_dealloc_bytes >= 8 * 1024);
    assert!(
        snap1.net_retained_bytes() >= 16 * 1024,
        "retained Vec should show positive net_retained_bytes: {}",
        snap1.net_retained_bytes()
    );
    assert!(snap1.duration_nanos > 0);

    let bytes_for = |profile: &culpert::Profile, name: &str| -> u64 {
        profile
            .entries
            .iter()
            .filter(|e| {
                e.span
                    .and_then(|id| profile.spans.get(&id))
                    .is_some_and(|m| m.name == name)
            })
            .map(|e| e.bytes_total)
            .sum()
    };

    assert_eq!(bytes_for(&snap1, "allocate_in_auto_named_span"), 16 * 1024);
    assert_eq!(bytes_for(&snap1, &dynamic_label), 8 * 1024);
    assert_eq!(bytes_for(&snap1, "long_lived_parent"), 4 * 1024);

    // Allocate again inside the still-open `long_lived_parent` AFTER snap1!
    let _second_chunk = vec![3u8; 12 * 1024];
    std::hint::black_box(&_second_chunk);
    std::hint::black_box(&retained);

    // Dropping `guard` snapshots and writes `out_path` before shutting down.
    drop(guard);

    let raw = std::fs::read(&out_path).expect("write_pprof_on_drop should create file");
    let decoded = culpert::pprof::decode_gzipped(&raw).expect("valid gzipped pprof");
    let md = culpert::pprof::metadata(&decoded);
    assert_eq!(md.get("suite").map(String::as_str), Some("exact_mode"));

    let diag = culpert::pprof::diagnostics(&decoded);
    assert!(diag.exact_alloc_bytes.unwrap_or(0) >= 12 * 1024);

    // Verify `long_lived_parent` kept its real name across snap1 -> drop snap!
    assert!(
        decoded
            .string_table
            .iter()
            .any(|s| s == "long_lived_parent"),
        "active span should retain its name across snapshots; string_table={:?}",
        decoded.string_table
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}
