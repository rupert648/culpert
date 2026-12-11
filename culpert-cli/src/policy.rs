//! CI regression policy (`culpert.toml` / `culpert.json`).
//!
//! Inspired by `hotpath.rs`'s `policy.toml`, a policy file lets each service
//! define:
//! - Default diff gates (`threshold_bytes`, `threshold_pct`, `min_span_bytes`,
//!   `min_z`, `min_profile_bytes`, `max_total_bytes`, `fail_on_new`)
//! - Glob-based `ignore` patterns for known-noisy spans (e.g. `"(no span)"`,
//!   `"telemetry::*"`)
//! - Per-span overrides & hard absolute byte ceilings (`max_bytes`) to catch
//!   gradual "death by a thousand cuts" allocation creep across PRs.

use crate::bytes::parse_byte_size;
use serde::Deserialize;
use std::path::Path;

#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub defaults: PolicyDefaults,
    pub ignore: Vec<String>,
    pub spans: Vec<SpanPolicy>,
}

#[derive(Clone, Debug, Default)]
pub struct PolicyDefaults {
    pub threshold_bytes: Option<u64>,
    pub threshold_pct: Option<f64>,
    pub min_span_bytes: Option<u64>,
    pub min_z: Option<f64>,
    pub min_profile_bytes: Option<u64>,
    pub max_total_bytes: Option<u64>,
    pub fail_on_new: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct SpanPolicy {
    pub pattern: String,
    pub threshold_bytes: Option<u64>,
    pub threshold_pct: Option<f64>,
    pub min_span_bytes: Option<u64>,
    pub min_z: Option<f64>,
    pub max_bytes: Option<u64>,
    pub fail_on_new: Option<bool>,
    pub ignore: Option<bool>,
}

/// Effective resolved rule for a specific span name.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedSpanRule {
    pub threshold_bytes: u64,
    pub threshold_pct: f64,
    pub min_span_bytes: u64,
    pub min_z: f64,
    pub max_bytes: Option<u64>,
    pub fail_on_new: bool,
    pub ignored: bool,
}

/// Raw serde schema supporting both integer and human-readable byte strings
/// (e.g. `1048576` or `"1 MiB"`).
#[derive(Deserialize)]
#[serde(untagged)]
enum ByteSpec {
    Int(u64),
    Str(String),
}

impl ByteSpec {
    fn into_bytes(self) -> Result<u64, String> {
        match self {
            ByteSpec::Int(n) => Ok(n),
            ByteSpec::Str(s) => parse_byte_size(&s),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    #[serde(default)]
    defaults: RawDefaults,
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    spans: Vec<RawSpanPolicy>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDefaults {
    threshold_bytes: Option<ByteSpec>,
    threshold_pct: Option<f64>,
    min_span_bytes: Option<ByteSpec>,
    min_z: Option<f64>,
    min_profile_bytes: Option<ByteSpec>,
    max_total_bytes: Option<ByteSpec>,
    fail_on_new: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpanPolicy {
    #[serde(rename = "match")]
    pattern: String,
    threshold_bytes: Option<ByteSpec>,
    threshold_pct: Option<f64>,
    min_span_bytes: Option<ByteSpec>,
    min_z: Option<f64>,
    max_bytes: Option<ByteSpec>,
    fail_on_new: Option<bool>,
    ignore: Option<bool>,
}

impl Policy {
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("read policy {}: {e}", path.display()))?;
        let raw: RawPolicy = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            serde_json::from_str(&content)
                .map_err(|e| format!("parse JSON policy {}: {e}", path.display()))?
        } else {
            toml::from_str(&content)
                .map_err(|e| format!("parse TOML policy {}: {e}", path.display()))?
        };
        Self::from_raw(raw).map_err(|e| format!("invalid policy {}: {e}", path.display()).into())
    }

    fn from_raw(raw: RawPolicy) -> Result<Self, String> {
        let defaults = PolicyDefaults {
            threshold_bytes: raw
                .defaults
                .threshold_bytes
                .map(ByteSpec::into_bytes)
                .transpose()?,
            threshold_pct: raw.defaults.threshold_pct,
            min_span_bytes: raw
                .defaults
                .min_span_bytes
                .map(ByteSpec::into_bytes)
                .transpose()?,
            min_z: raw.defaults.min_z,
            min_profile_bytes: raw
                .defaults
                .min_profile_bytes
                .map(ByteSpec::into_bytes)
                .transpose()?,
            max_total_bytes: raw
                .defaults
                .max_total_bytes
                .map(ByteSpec::into_bytes)
                .transpose()?,
            fail_on_new: raw.defaults.fail_on_new,
        };

        let mut spans = Vec::with_capacity(raw.spans.len());
        for sp in raw.spans {
            spans.push(SpanPolicy {
                pattern: sp.pattern,
                threshold_bytes: sp.threshold_bytes.map(ByteSpec::into_bytes).transpose()?,
                threshold_pct: sp.threshold_pct,
                min_span_bytes: sp.min_span_bytes.map(ByteSpec::into_bytes).transpose()?,
                min_z: sp.min_z,
                max_bytes: sp.max_bytes.map(ByteSpec::into_bytes).transpose()?,
                fail_on_new: sp.fail_on_new,
                ignore: sp.ignore,
            });
        }

        Ok(Self {
            defaults,
            ignore: raw.ignore,
            spans,
        })
    }

    /// Resolve effective rule for `span_name`, combining base defaults,
    /// top-level ignore patterns (plus CLI `--ignore`), and any matching
    /// `[[spans]]` entries (applied in order, later rules override earlier).
    pub fn resolve(
        &self,
        span_name: &str,
        base: ResolvedSpanRule,
        extra_ignores: &[String],
    ) -> ResolvedSpanRule {
        let mut rule = base;
        if self.ignore.iter().any(|p| glob_match(p, span_name))
            || extra_ignores.iter().any(|p| glob_match(p, span_name))
        {
            rule.ignored = true;
        }
        for sp in &self.spans {
            if glob_match(&sp.pattern, span_name) {
                if let Some(v) = sp.threshold_bytes {
                    rule.threshold_bytes = v;
                }
                if let Some(v) = sp.threshold_pct {
                    rule.threshold_pct = v;
                }
                if let Some(v) = sp.min_span_bytes {
                    rule.min_span_bytes = v;
                }
                if let Some(v) = sp.min_z {
                    rule.min_z = v;
                }
                if let Some(v) = sp.max_bytes {
                    rule.max_bytes = Some(v);
                }
                if let Some(v) = sp.fail_on_new {
                    rule.fail_on_new = v;
                }
                if let Some(v) = sp.ignore {
                    rule.ignored = v;
                }
            }
        }
        rule
    }
}

/// Simple iterative glob matcher supporting `*` (0+ chars) and `?` (1 char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_expected_patterns() {
        assert!(glob_match("telemetry::*", "telemetry::flush_metrics"));
        assert!(!glob_match("telemetry::*", "http::handle"));
        assert!(glob_match("*@stage_a#*", "foo.yaml@stage_a#r1"));
        assert!(glob_match("span_?", "span_1"));
        assert!(!glob_match("span_?", "span_12"));
        assert!(glob_match("(no span)", "(no span)"));
    }

    #[test]
    fn parses_toml_policy_and_resolves_overrides() {
        let toml_str = r#"
ignore = ["(no span)", "telemetry::*"]

[defaults]
threshold_bytes = "512 KiB"
threshold_pct = 8.0
min_z = 2.0
max_total_bytes = "100 MiB"

[[spans]]
match = "hot_*"
threshold_pct = 2.5
max_bytes = "10 MiB"
"#;
        let raw: RawPolicy = toml::from_str(toml_str).unwrap();
        let policy = Policy::from_raw(raw).unwrap();
        assert_eq!(policy.defaults.threshold_bytes, Some(512 * 1024));
        assert_eq!(policy.defaults.max_total_bytes, Some(100 * 1024 * 1024));

        let base = ResolvedSpanRule {
            threshold_bytes: 512 * 1024,
            threshold_pct: 8.0,
            min_span_bytes: 0,
            min_z: 2.0,
            max_bytes: None,
            fail_on_new: true,
            ignored: false,
        };
        let r_ignored = policy.resolve("telemetry::send", base, &[]);
        assert!(r_ignored.ignored);

        let r_hot = policy.resolve("hot_eval", base, &[]);
        assert!(!r_hot.ignored);
        assert_eq!(r_hot.threshold_pct, 2.5);
        assert_eq!(r_hot.max_bytes, Some(10 * 1024 * 1024));
    }
}
