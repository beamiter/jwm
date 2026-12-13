//! Phase 5 performance contract: versioned baselines, system labels, and
//! regression budgets.
//!
//! A baseline is a machine-readable snapshot of the contract's benchmark
//! scenarios, permanently attached to the identity of the system that
//! produced it. Comparison is only defined between two results carrying the
//! same complete label — the contract's rule that unlabeled results from
//! different systems must never be compared as if they were the same
//! benchmark is enforced here, not left to reviewer discipline.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCHEMA_VERSION: u32 = 1;

/// Named scenarios. Older v1 baselines may lack the two timing series.
pub const SCENARIOS: &[&str] = &[
    "idle",
    "steady_frame",
    "frame_cadence",
    "swap_duration",
    "damage_redraw",
    "input_latency",
    "allocation_steady",
    "multi_monitor",
    "direct_scanout",
];

/// Identity of the measured system. Two results are comparable only when
/// every field matches exactly and none is empty or `"unknown"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemLabel {
    pub cpu: String,
    pub gpu: String,
    pub driver: String,
    pub kernel: String,
    pub backend: String,
    pub renderer_api: String,
    pub resolution: String,
    /// Hash of the effective configuration; configuration changes create a
    /// different benchmark, not a comparable run.
    pub config_fingerprint: String,
}

impl SystemLabel {
    /// Label fields still unknown; a non-empty result makes the baseline
    /// unusable for comparison.
    #[must_use]
    pub fn incomplete_fields(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        for (name, value) in [
            ("cpu", &self.cpu),
            ("gpu", &self.gpu),
            ("driver", &self.driver),
            ("kernel", &self.kernel),
            ("backend", &self.backend),
            ("renderer_api", &self.renderer_api),
            ("resolution", &self.resolution),
            ("config_fingerprint", &self.config_fingerprint),
        ] {
            if value.trim().is_empty() || value.trim().eq_ignore_ascii_case("unknown") {
                missing.push(name);
            }
        }
        missing
    }

    /// Fields that differ from `other`, by name.
    #[must_use]
    pub fn differing_fields(&self, other: &Self) -> Vec<&'static str> {
        let mut differs = Vec::new();
        for (name, a, b) in [
            ("cpu", &self.cpu, &other.cpu),
            ("gpu", &self.gpu, &other.gpu),
            ("driver", &self.driver, &other.driver),
            ("kernel", &self.kernel, &other.kernel),
            ("backend", &self.backend, &other.backend),
            ("renderer_api", &self.renderer_api, &other.renderer_api),
            ("resolution", &self.resolution, &other.resolution),
            (
                "config_fingerprint",
                &self.config_fingerprint,
                &other.config_fingerprint,
            ),
        ] {
            if a != b {
                differs.push(name);
            }
        }
        differs
    }

    /// Bounded, filesystem-safe name that identifies all exact label fields.
    /// The versioned FNV-1a suffix is stable, not a security or collision proof.
    #[must_use]
    pub fn slug(&self) -> String {
        let sanitize = |value: &str| {
            value
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .split('-')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-")
                .chars()
                .take(24)
                .collect::<String>()
                .trim_end_matches('-')
                .to_string()
        };
        let mut fingerprint = 0xcbf29ce484222325u64;
        for field in [
            &self.cpu,
            &self.gpu,
            &self.driver,
            &self.kernel,
            &self.backend,
            &self.renderer_api,
            &self.resolution,
            &self.config_fingerprint,
        ] {
            // Length framing distinguishes e.g. ("ab", "c") from ("a", "bc").
            // Bytes, case and field order are part of the comparison identity.
            for byte in (field.len() as u64)
                .to_le_bytes()
                .into_iter()
                .chain(field.bytes())
            {
                fingerprint ^= u64::from(byte);
                fingerprint = fingerprint.wrapping_mul(0x100000001b3);
            }
        }
        format!(
            "{}-{}-{}-v1-{fingerprint:016x}",
            sanitize(&self.backend),
            sanitize(&self.renderer_api),
            sanitize(&self.gpu)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScenarioStatus {
    Recorded,
    Skipped,
}

/// Timing meaning belongs to the sample, not the metric's legacy name.
/// In particular a CPU heuristic cannot be compared with presentation feedback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasurementSemantics {
    pub measurement_kind: String,
    pub source: String,
    pub clock_domain: String,
    pub workload: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub status: ScenarioStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<MeasurementSemantics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, f64>,
}

impl ScenarioResult {
    #[must_use]
    pub fn recorded(metrics: BTreeMap<String, f64>) -> Self {
        Self {
            status: ScenarioStatus::Recorded,
            measurement: None,
            reason: None,
            metrics,
        }
    }

    #[must_use]
    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            status: ScenarioStatus::Skipped,
            measurement: None,
            reason: Some(reason.into()),
            metrics: BTreeMap::new(),
        }
    }
}

/// One labeled performance snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfBaselineV1 {
    pub schema_version: u32,
    pub recorded_at: String,
    pub jwm_version: String,
    pub label: SystemLabel,
    pub scenarios: BTreeMap<String, ScenarioResult>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Candidate must not exceed baseline × ratio (frame times, latency, …).
    LowerIsBetter,
    /// Candidate must not fall below baseline × ratio (frame rate).
    HigherIsBetter,
    /// Candidate must equal the baseline (structural facts such as monitor
    /// count and refresh rate).
    Exact,
}

/// A regression budget for one metric of one scenario.
#[derive(Clone, Debug, Serialize)]
pub struct BudgetRule {
    pub scenario: &'static str,
    pub metric: &'static str,
    pub direction: Direction,
    /// Allowed candidate/baseline ratio (>= 1.0 for lower-is-better head
    /// room, <= 1.0 for higher-is-better floors, ignored for `Exact`).
    pub ratio: f64,
    /// Absolute guard rail applied to the candidate regardless of the
    /// baseline value: a cap for lower-is-better metrics, a floor for
    /// higher-is-better ones.
    pub absolute: Option<f64>,
    /// Whether a candidate that lacks this metric while the baseline has it
    /// fails the gate. `false` only for metrics whose presence depends on the
    /// recording conditions rather than on JWM's behavior; those report such
    /// a pair as not comparable instead.
    pub fail_closed: bool,
}

/// The version-1 regression budgets. Ratios bound drift against the
/// baseline; absolute values are generous guard rails calibrated from the
/// first recorded baseline (see docs/performance.md).
#[must_use]
pub fn default_budgets() -> Vec<BudgetRule> {
    use Direction::{Exact, HigherIsBetter, LowerIsBetter};
    let rule = |scenario: &'static str, metric, direction, ratio, absolute| BudgetRule {
        scenario,
        metric,
        direction,
        ratio,
        absolute,
        // Input latency exists only if pointer input reached measured
        // frames, and allocation counts only in a jwm built with
        // `alloc-counter`; neither is part of the label, so a candidate that
        // lacks them says nothing about a regression. A stalled benchmark
        // still fails the gate through `steady_frame`.
        fail_closed: !matches!(scenario, "input_latency" | "allocation_steady"),
    };
    vec![
        rule("idle", "cpu_percent_avg", LowerIsBetter, 1.50, Some(10.0)),
        rule("idle", "wakeups_per_s", LowerIsBetter, 1.50, Some(600.0)),
        rule("idle", "rss_mb", LowerIsBetter, 1.30, Some(2048.0)),
        rule(
            "steady_frame",
            "frame_time_avg_ms",
            LowerIsBetter,
            1.10,
            None,
        ),
        rule(
            "steady_frame",
            "frame_time_p50_ms",
            LowerIsBetter,
            1.10,
            None,
        ),
        rule(
            "steady_frame",
            "frame_time_p95_ms",
            LowerIsBetter,
            1.15,
            None,
        ),
        rule(
            "steady_frame",
            "frame_time_p99_ms",
            LowerIsBetter,
            1.25,
            None,
        ),
        rule("steady_frame", "fps_avg", HigherIsBetter, 0.90, None),
        // A faster render pass cannot excuse fewer updates or longer tails.
        // Individual swap durations include deliberate driver waits and are
        // diagnostic only. Gate their effect on actual cadence instead.
        rule("frame_cadence", "cadence_hz", HigherIsBetter, 0.90, None),
        rule(
            "frame_cadence",
            "interval_p95_ms",
            LowerIsBetter,
            1.15,
            None,
        ),
        rule(
            "frame_cadence",
            "interval_p99_ms",
            LowerIsBetter,
            1.25,
            None,
        ),
        rule(
            "damage_redraw",
            "dirty_fraction_avg_percent",
            LowerIsBetter,
            1.25,
            Some(100.0),
        ),
        rule(
            "damage_redraw",
            "dirty_regions_avg",
            LowerIsBetter,
            1.50,
            None,
        ),
        rule(
            "input_latency",
            "input_latency_p50_ms",
            LowerIsBetter,
            1.10,
            None,
        ),
        rule(
            "input_latency",
            "input_latency_p95_ms",
            LowerIsBetter,
            1.15,
            None,
        ),
        rule(
            "input_latency",
            "input_latency_p99_ms",
            LowerIsBetter,
            1.25,
            None,
        ),
        rule(
            "allocation_steady",
            "allocs_per_frame",
            LowerIsBetter,
            1.15,
            None,
        ),
        rule("multi_monitor", "monitor_count", Exact, 1.0, None),
        rule("multi_monitor", "refresh_hz", Exact, 1.0, None),
        rule(
            "direct_scanout",
            "scanout_toggles_per_minute",
            LowerIsBetter,
            2.00,
            Some(120.0),
        ),
    ]
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictOutcome {
    /// Both sides measured the metric and the candidate is within budget.
    Pass,
    /// The candidate breached a budget, or lost a measurement the baseline
    /// recorded (skipped scenario or absent metric) under a fail-closed rule.
    Violation,
    /// One side has no measurement to compare: the baseline, or the
    /// candidate under a rule that is not fail-closed. Never a failure.
    NotComparable,
}

#[derive(Clone, Debug, Serialize)]
pub struct Verdict {
    pub scenario: String,
    pub metric: String,
    pub outcome: VerdictOutcome,
    pub baseline: Option<f64>,
    pub candidate: Option<f64>,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompareReport {
    pub passed: bool,
    pub verdicts: Vec<Verdict>,
}

/// Evaluate `candidate` against `baseline` under `budgets`.
///
/// # Errors
///
/// Refuses (rather than reports) when the results are not comparable at all:
/// mismatched schema versions, an incomplete label on either side, or labels
/// that identify different systems or configurations. Recorded metrics must
/// be finite and nonnegative before any budget is evaluated.
pub fn compare(
    baseline: &PerfBaselineV1,
    candidate: &PerfBaselineV1,
    budgets: &[BudgetRule],
) -> Result<CompareReport, String> {
    for rule in budgets {
        if rule.direction == Direction::Exact {
            // Exact comparisons ignore ratio and absolute bounds by design.
            continue;
        }
        let valid_ratio = rule.ratio.is_finite()
            && match rule.direction {
                Direction::LowerIsBetter => rule.ratio >= 1.0,
                Direction::HigherIsBetter => (0.0..=1.0).contains(&rule.ratio),
                Direction::Exact => unreachable!(),
            };
        if !valid_ratio {
            return Err(format!(
                "invalid budget for {}.{}: ratio is outside its supported range",
                rule.scenario, rule.metric
            ));
        }
        if rule
            .absolute
            .is_some_and(|limit| !limit.is_finite() || limit < 0.0)
        {
            return Err(format!(
                "invalid budget for {}.{}: absolute limit must be finite and nonnegative",
                rule.scenario, rule.metric
            ));
        }
    }
    for (role, snapshot) in [("baseline", baseline), ("candidate", candidate)] {
        if snapshot.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "{role} uses schema version {}, this tool understands {}",
                snapshot.schema_version, SCHEMA_VERSION
            ));
        }
        let incomplete = snapshot.label.incomplete_fields();
        if !incomplete.is_empty() {
            return Err(format!(
                "{role} is not fully labeled (missing {}); unlabeled results \
                 must never be compared",
                incomplete.join(", ")
            ));
        }
        for (scenario, result) in &snapshot.scenarios {
            if result.status != ScenarioStatus::Recorded {
                continue;
            }
            for (metric, value) in &result.metrics {
                if !value.is_finite() || *value < 0.0 {
                    return Err(format!(
                        "{role} contains invalid metric {scenario}.{metric}: \
                         expected a finite nonnegative value"
                    ));
                }
            }
        }
    }
    let differing = baseline.label.differing_fields(&candidate.label);
    if !differing.is_empty() {
        return Err(format!(
            "labels identify different systems (differing: {}); results from \
             different systems are different benchmarks",
            differing.join(", ")
        ));
    }

    for (name, base) in &baseline.scenarios {
        if let Some(candidate) = candidate.scenarios.get(name)
            && base.status == ScenarioStatus::Recorded
            && candidate.status == ScenarioStatus::Recorded
            && base.measurement != candidate.measurement
        {
            return Err(format!(
                "{name} measurement semantics differ; re-record the baseline with matching clocks, source and workload"
            ));
        }
    }
    let mut verdicts = Vec::new();
    for rule in budgets {
        verdicts.push(evaluate(baseline, candidate, rule));
    }
    let passed = verdicts
        .iter()
        .all(|verdict| verdict.outcome != VerdictOutcome::Violation);
    Ok(CompareReport { passed, verdicts })
}

fn metric_of(
    snapshot: &PerfBaselineV1,
    scenario: &str,
    metric: &str,
) -> Result<Option<f64>, String> {
    match snapshot.scenarios.get(scenario) {
        None => Err(format!("scenario {scenario} absent")),
        Some(result) if result.status == ScenarioStatus::Skipped => Err(result
            .reason
            .clone()
            .unwrap_or_else(|| format!("scenario {scenario} skipped"))),
        Some(result) => Ok(result.metrics.get(metric).copied()),
    }
}

fn evaluate(baseline: &PerfBaselineV1, candidate: &PerfBaselineV1, rule: &BudgetRule) -> Verdict {
    let verdict = |outcome, base: Option<f64>, cand: Option<f64>, detail: String| Verdict {
        scenario: rule.scenario.to_string(),
        metric: rule.metric.to_string(),
        outcome,
        baseline: base,
        candidate: cand,
        detail,
    };

    let base = match metric_of(baseline, rule.scenario, rule.metric) {
        Ok(Some(value)) => value,
        Ok(None) => {
            return verdict(
                VerdictOutcome::NotComparable,
                None,
                None,
                "metric absent from baseline".into(),
            );
        }
        Err(reason) => {
            return verdict(
                VerdictOutcome::NotComparable,
                None,
                None,
                format!("baseline: {reason}"),
            );
        }
    };
    // The baseline measured this metric, so a candidate without it lost
    // coverage rather than hit an environment limit both runs share. Fail
    // closed: a candidate that stalls so badly its benchmark never completes
    // must not pass the gate by producing no numbers at all. Rules whose
    // metric depends on the recording conditions opt out; see `fail_closed`.
    let lost = if rule.fail_closed {
        VerdictOutcome::Violation
    } else {
        VerdictOutcome::NotComparable
    };
    let cand = match metric_of(candidate, rule.scenario, rule.metric) {
        Ok(Some(value)) => value,
        Ok(None) => {
            return verdict(
                lost,
                Some(base),
                None,
                format!("candidate lost a metric the baseline recorded ({base:.3})"),
            );
        }
        Err(reason) => {
            return verdict(
                lost,
                Some(base),
                None,
                format!("candidate lost a measurement the baseline recorded ({base:.3}): {reason}"),
            );
        }
    };

    // Absolute guard rail first: it applies independent of the baseline.
    if let Some(limit) = rule.absolute {
        let breached = match rule.direction {
            Direction::LowerIsBetter => cand > limit,
            Direction::HigherIsBetter => cand < limit,
            Direction::Exact => false,
        };
        if breached {
            return verdict(
                VerdictOutcome::Violation,
                Some(base),
                Some(cand),
                format!("candidate {cand:.3} breaches the absolute limit {limit:.3}"),
            );
        }
    }

    let outcome = match rule.direction {
        Direction::Exact => {
            if (cand - base).abs() <= 1e-9 {
                (VerdictOutcome::Pass, format!("{cand:.3} matches exactly"))
            } else {
                (
                    VerdictOutcome::Violation,
                    format!("{cand:.3} differs from required exact {base:.3}"),
                )
            }
        }
        Direction::LowerIsBetter => {
            if base == 0.0 {
                // No meaningful ratio; the absolute rail above is the only
                // enforceable bound, so a zero baseline passes by ratio.
                (
                    VerdictOutcome::Pass,
                    format!("baseline 0; candidate {cand:.3} bounded only by the absolute limit"),
                )
            } else if cand <= base * rule.ratio {
                (
                    VerdictOutcome::Pass,
                    format!(
                        "{cand:.3} within {:.0}% of baseline {base:.3}",
                        (rule.ratio - 1.0) * 100.0
                    ),
                )
            } else {
                (
                    VerdictOutcome::Violation,
                    format!(
                        "{cand:.3} exceeds baseline {base:.3} by more than the {:.0}% budget",
                        (rule.ratio - 1.0) * 100.0
                    ),
                )
            }
        }
        Direction::HigherIsBetter => {
            if cand >= base * rule.ratio {
                (
                    VerdictOutcome::Pass,
                    format!(
                        "{cand:.3} keeps at least {:.0}% of baseline {base:.3}",
                        rule.ratio * 100.0
                    ),
                )
            } else {
                (
                    VerdictOutcome::Violation,
                    format!(
                        "{cand:.3} falls below {:.0}% of baseline {base:.3}",
                        rule.ratio * 100.0
                    ),
                )
            }
        }
    };
    verdict(outcome.0, Some(base), Some(cand), outcome.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label() -> SystemLabel {
        SystemLabel {
            cpu: "Test CPU".into(),
            gpu: "Test GPU".into(),
            driver: "555.0".into(),
            kernel: "6.17.0".into(),
            backend: "xcb".into(),
            renderer_api: "glx/opengl".into(),
            resolution: "2560x1440".into(),
            config_fingerprint: "abcd1234".into(),
        }
    }

    fn snapshot(scenarios: &[(&str, ScenarioResult)]) -> PerfBaselineV1 {
        PerfBaselineV1 {
            schema_version: SCHEMA_VERSION,
            recorded_at: "2026-07-25T00:00:00Z".into(),
            jwm_version: "0.2.0".into(),
            label: label(),
            scenarios: scenarios
                .iter()
                .map(|(name, result)| ((*name).to_string(), result.clone()))
                .collect(),
        }
    }

    fn recorded(metrics: &[(&str, f64)]) -> ScenarioResult {
        ScenarioResult::recorded(
            metrics
                .iter()
                .map(|(name, value)| ((*name).to_string(), *value))
                .collect(),
        )
    }

    #[test]
    fn cpu_heuristics_cannot_be_compared_to_presentation_feedback() {
        let mut base = snapshot(&[("input_latency", recorded(&[("input_latency_p95_ms", 2.0)]))]);
        base.scenarios.get_mut("input_latency").unwrap().measurement = Some(MeasurementSemantics {
            measurement_kind: "heuristic".into(),
            source: "cpu".into(),
            clock_domain: "monotonic".into(),
            workload: "ambient".into(),
        });
        let mut candidate = base.clone();
        candidate
            .scenarios
            .get_mut("input_latency")
            .unwrap()
            .measurement
            .as_mut()
            .unwrap()
            .measurement_kind = "presentation_feedback".into();
        assert!(
            compare(&base, &candidate, &default_budgets())
                .unwrap_err()
                .contains("semantics differ")
        );
        // Old snapshots remain readable, but cannot silently compete against
        // a newly labelled timing implementation.
        candidate
            .scenarios
            .get_mut("input_latency")
            .unwrap()
            .measurement = None;
        assert!(compare(&base, &candidate, &default_budgets()).is_err());
    }

    #[test]
    fn baselines_round_trip_through_json() {
        let baseline = snapshot(&[
            ("idle", recorded(&[("cpu_percent_avg", 1.5)])),
            ("steady_frame", ScenarioResult::skipped("no compositor")),
        ]);
        let encoded = serde_json::to_string_pretty(&baseline).unwrap();
        let decoded: PerfBaselineV1 = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, baseline);
    }

    #[test]
    fn unlabeled_results_are_refused() {
        let mut unlabeled = snapshot(&[]);
        unlabeled.label.gpu = "unknown".into();
        let complete = snapshot(&[]);
        let error = compare(&unlabeled, &complete, &default_budgets()).unwrap_err();
        assert!(error.contains("not fully labeled"));
        assert!(error.contains("gpu"));
        let error = compare(&complete, &unlabeled, &default_budgets()).unwrap_err();
        assert!(error.contains("candidate"));
    }

    #[test]
    fn results_from_different_systems_are_refused() {
        let baseline = snapshot(&[]);
        let mut other = snapshot(&[]);
        other.label.gpu = "Other GPU".into();
        other.label.config_fingerprint = "ffff0000".into();
        let error = compare(&baseline, &other, &default_budgets()).unwrap_err();
        assert!(error.contains("different systems"));
        assert!(error.contains("gpu"));
        assert!(error.contains("config_fingerprint"));
    }

    #[test]
    fn schema_version_mismatch_is_refused() {
        let baseline = snapshot(&[]);
        let mut future = snapshot(&[]);
        future.schema_version = SCHEMA_VERSION + 1;
        let error = compare(&baseline, &future, &default_budgets()).unwrap_err();
        assert!(error.contains("schema version"));
    }

    #[test]
    fn a_regression_beyond_budget_is_a_violation() {
        let baseline = snapshot(&[(
            "steady_frame",
            recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
        )]);
        let candidate = snapshot(&[(
            "steady_frame",
            recorded(&[("frame_time_p95_ms", 2.5), ("fps_avg", 60.0)]),
        )]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(!report.passed);
        let violation = report
            .verdicts
            .iter()
            .find(|verdict| verdict.metric == "frame_time_p95_ms")
            .unwrap();
        assert_eq!(violation.outcome, VerdictOutcome::Violation);
    }

    #[test]
    fn invalid_recorded_metrics_cannot_masquerade_as_performance_improvements() {
        let baseline = snapshot(&[(
            "steady_frame",
            recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
        )]);
        for invalid in [-0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut corrupt = baseline.clone();
            corrupt
                .scenarios
                .get_mut("steady_frame")
                .unwrap()
                .metrics
                .insert("frame_time_p95_ms".into(), invalid);
            for (base, candidate, role) in [
                (&baseline, &corrupt, "candidate"),
                (&corrupt, &baseline, "baseline"),
            ] {
                let error = compare(base, candidate, &default_budgets()).unwrap_err();
                assert!(error.contains(role), "{error}");
                assert!(error.contains("steady_frame.frame_time_p95_ms"), "{error}");
            }
        }

        // A negative value is valid JSON, so malformed files need this gate
        // even though JSON itself rejects NaN and infinity.
        let negative = snapshot(&[("steady_frame", recorded(&[("frame_time_p95_ms", -1.0)]))]);
        let loaded: PerfBaselineV1 =
            serde_json::from_str(&serde_json::to_string(&negative).unwrap()).unwrap();
        assert!(compare(&baseline, &loaded, &default_budgets()).is_err());
        let zero = snapshot(&[("steady_frame", recorded(&[("frame_time_p95_ms", 0.0)]))]);
        assert!(compare(&baseline, &zero, &default_budgets()).is_ok());
    }

    #[test]
    fn invalid_budget_bounds_cannot_silently_disable_the_gate() {
        let snapshot = snapshot(&[
            (
                "steady_frame",
                recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
            ),
            ("multi_monitor", recorded(&[("monitor_count", 2.0)])),
        ]);
        let rules = default_budgets();
        for (direction, metric, invalid_ratios) in [
            (
                Direction::LowerIsBetter,
                "frame_time_p95_ms",
                vec![0.5, -1.0, f64::NAN, f64::INFINITY],
            ),
            (
                Direction::HigherIsBetter,
                "fps_avg",
                vec![1.1, -1.0, f64::NAN, f64::NEG_INFINITY],
            ),
        ] {
            let template = rules.iter().find(|rule| rule.metric == metric).unwrap();
            for ratio in invalid_ratios {
                let mut rule = template.clone();
                rule.direction = direction;
                rule.ratio = ratio;
                let error = compare(&snapshot, &snapshot, &[rule]).unwrap_err();
                assert!(error.contains("invalid budget"), "{error}");
                assert!(error.contains(metric), "{error}");
            }
            for limit in [-1.0, f64::NAN, f64::INFINITY] {
                let mut rule = template.clone();
                rule.absolute = Some(limit);
                assert!(
                    compare(&snapshot, &snapshot, &[rule])
                        .unwrap_err()
                        .contains("absolute limit")
                );
            }
        }
        assert!(compare(&snapshot, &snapshot, &rules).unwrap().passed);

        for (metric, ratio) in [
            ("frame_time_p95_ms", 1.0),
            ("fps_avg", 0.0),
            ("fps_avg", 1.0),
        ] {
            let mut rule = rules
                .iter()
                .find(|rule| rule.metric == metric)
                .unwrap()
                .clone();
            rule.ratio = ratio;
            rule.absolute = None;
            assert!(
                compare(&snapshot, &snapshot, &[rule.clone()])
                    .unwrap()
                    .passed
            );
            rule.absolute = Some(0.0);
            // Zero is a valid bound; whether it passes is decided by the
            // metric direction rather than by budget validation.
            assert!(compare(&snapshot, &snapshot, &[rule]).is_ok());
        }

        let mut exact = rules
            .iter()
            .find(|rule| rule.direction == Direction::Exact)
            .unwrap()
            .clone();
        exact.ratio = f64::NAN;
        exact.absolute = Some(-1.0);
        let report = compare(&snapshot, &snapshot, &[exact]).unwrap();
        assert_eq!(report.verdicts[0].outcome, VerdictOutcome::Pass);
    }

    #[test]
    fn drift_within_budget_passes() {
        let baseline = snapshot(&[(
            "steady_frame",
            recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
        )]);
        let candidate = snapshot(&[(
            "steady_frame",
            recorded(&[("frame_time_p95_ms", 2.2), ("fps_avg", 58.0)]),
        )]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(report.passed);
    }

    #[test]
    fn higher_is_better_floors_frame_rate() {
        let baseline = snapshot(&[("steady_frame", recorded(&[("fps_avg", 60.0)]))]);
        let candidate = snapshot(&[("steady_frame", recorded(&[("fps_avg", 50.0)]))]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(!report.passed);
    }

    #[test]
    fn exact_metrics_must_match() {
        let baseline = snapshot(&[(
            "multi_monitor",
            recorded(&[("monitor_count", 2.0), ("refresh_hz", 144.0)]),
        )]);
        let candidate = snapshot(&[(
            "multi_monitor",
            recorded(&[("monitor_count", 1.0), ("refresh_hz", 144.0)]),
        )]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(!report.passed);
    }

    #[test]
    fn absolute_limits_bind_even_against_a_zero_baseline() {
        let baseline = snapshot(&[(
            "direct_scanout",
            recorded(&[("scanout_toggles_per_minute", 0.0)]),
        )]);
        let flapping = snapshot(&[(
            "direct_scanout",
            recorded(&[("scanout_toggles_per_minute", 500.0)]),
        )]);
        let report = compare(&baseline, &flapping, &default_budgets()).unwrap();
        assert!(!report.passed);

        let quiet = snapshot(&[(
            "direct_scanout",
            recorded(&[("scanout_toggles_per_minute", 4.0)]),
        )]);
        let report = compare(&baseline, &quiet, &default_budgets()).unwrap();
        assert!(report.passed);
    }

    #[test]
    fn skipped_scenarios_are_not_comparable_but_not_failures() {
        let baseline = snapshot(&[(
            "allocation_steady",
            ScenarioResult::skipped("allocation counter not compiled in"),
        )]);
        let candidate = snapshot(&[(
            "allocation_steady",
            ScenarioResult::skipped("allocation counter not compiled in"),
        )]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(report.passed);
        let alloc = report
            .verdicts
            .iter()
            .find(|verdict| verdict.scenario == "allocation_steady")
            .unwrap();
        assert_eq!(alloc.outcome, VerdictOutcome::NotComparable);
    }

    #[test]
    fn a_candidate_that_skipped_a_recorded_scenario_fails_the_gate() {
        let baseline = snapshot(&[(
            "steady_frame",
            recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
        )]);
        let stalled = snapshot(&[(
            "steady_frame",
            ScenarioResult::skipped("benchmark did not complete within 300s"),
        )]);
        let report = compare(&baseline, &stalled, &default_budgets()).unwrap();
        assert!(!report.passed);
        let lost = report
            .verdicts
            .iter()
            .find(|verdict| verdict.metric == "frame_time_p95_ms")
            .unwrap();
        assert_eq!(lost.outcome, VerdictOutcome::Violation);
        assert_eq!(lost.baseline, Some(2.0));
        assert_eq!(lost.candidate, None);
        assert!(lost.detail.contains("did not complete within 300s"));

        // A scenario missing from the candidate entirely is the same loss.
        let report = compare(&baseline, &snapshot(&[]), &default_budgets()).unwrap();
        assert!(!report.passed);
    }

    #[test]
    fn a_candidate_missing_a_recorded_metric_fails_the_gate() {
        let baseline = snapshot(&[(
            "steady_frame",
            recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
        )]);
        let candidate = snapshot(&[("steady_frame", recorded(&[("fps_avg", 60.0)]))]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(!report.passed);
        let lost = report
            .verdicts
            .iter()
            .find(|verdict| verdict.metric == "frame_time_p95_ms")
            .unwrap();
        assert_eq!(lost.outcome, VerdictOutcome::Violation);
        assert_eq!(lost.candidate, None);
    }

    #[test]
    fn a_candidate_gaining_a_scenario_the_baseline_skipped_is_not_a_failure() {
        let baseline = snapshot(&[(
            "allocation_steady",
            ScenarioResult::skipped("allocation counter not compiled in"),
        )]);
        let candidate = snapshot(&[("allocation_steady", recorded(&[("allocs_per_frame", 3.0)]))]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(report.passed);
        let alloc = report
            .verdicts
            .iter()
            .find(|verdict| verdict.scenario == "allocation_steady")
            .unwrap();
        assert_eq!(alloc.outcome, VerdictOutcome::NotComparable);
    }

    #[test]
    fn a_candidate_without_input_timestamps_is_not_comparable_rather_than_failing() {
        // An interactive baseline session observed input; a scripted
        // candidate recorded right after a restart saw none. Nothing
        // regressed, so the gate must not fail on it.
        let baseline = snapshot(&[
            (
                "steady_frame",
                recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
            ),
            (
                "input_latency",
                recorded(&[
                    ("input_latency_p50_ms", 4.0),
                    ("input_latency_p95_ms", 8.0),
                    ("input_latency_p99_ms", 12.0),
                ]),
            ),
        ]);
        let candidate = snapshot(&[
            (
                "steady_frame",
                recorded(&[("frame_time_p95_ms", 2.0), ("fps_avg", 60.0)]),
            ),
            (
                "input_latency",
                ScenarioResult::skipped(
                    "no input-to-present timestamps observed during the window",
                ),
            ),
        ]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(report.passed);
        let latency: Vec<_> = report
            .verdicts
            .iter()
            .filter(|verdict| verdict.scenario == "input_latency")
            .collect();
        assert_eq!(latency.len(), 3);
        for verdict in latency {
            assert_eq!(verdict.outcome, VerdictOutcome::NotComparable);
            assert!(verdict.detail.contains("no input-to-present timestamps"));
        }
    }

    #[test]
    fn a_candidate_built_without_the_allocation_counter_is_not_comparable() {
        let baseline = snapshot(&[("allocation_steady", recorded(&[("allocs_per_frame", 3.0)]))]);
        let candidate = snapshot(&[(
            "allocation_steady",
            ScenarioResult::skipped("allocation counter not compiled in"),
        )]);
        let report = compare(&baseline, &candidate, &default_budgets()).unwrap();
        assert!(report.passed);
        let alloc = report
            .verdicts
            .iter()
            .find(|verdict| verdict.scenario == "allocation_steady")
            .unwrap();
        assert_eq!(alloc.outcome, VerdictOutcome::NotComparable);
    }

    #[test]
    fn faster_cpu_rendering_cannot_mask_a_cadence_regression() {
        let cpu = |fps| recorded(&[("fps_avg", fps)]);
        let cadence = |hz, p95, p99| {
            recorded(&[
                ("cadence_hz", hz),
                ("interval_p95_ms", p95),
                ("interval_p99_ms", p99),
            ])
        };
        let baseline = snapshot(&[
            ("steady_frame", cpu(240.0)),
            ("frame_cadence", cadence(120.0, 9.0, 10.0)),
        ]);
        for candidate in [
            cadence(60.0, 9.0, 10.0),
            cadence(120.0, 12.0, 12.0),
            cadence(120.0, 9.0, 13.0),
            ScenarioResult::skipped("stale data"),
        ] {
            let newer = snapshot(&[("steady_frame", cpu(300.0)), ("frame_cadence", candidate)]);
            assert!(
                !compare(&baseline, &newer, &default_budgets())
                    .unwrap()
                    .passed
            );
        }
        // Old baselines can still compare the original CPU field.
        let old = snapshot(&[("steady_frame", cpu(240.0))]);
        let report = compare(&old, &baseline, &default_budgets()).unwrap();
        assert!(report.passed);
        assert!(
            report
                .verdicts
                .iter()
                .filter(|v| v.scenario == "frame_cadence")
                .all(|v| v.outcome == VerdictOutcome::NotComparable)
        );
    }

    #[test]
    fn only_condition_dependent_scenarios_opt_out_of_failing_closed() {
        for rule in default_budgets() {
            let optional = matches!(rule.scenario, "input_latency" | "allocation_steady");
            assert_eq!(
                rule.fail_closed, !optional,
                "{}/{}",
                rule.scenario, rule.metric
            );
        }
    }

    #[test]
    fn every_budget_rule_targets_a_contract_scenario() {
        for rule in default_budgets() {
            assert!(
                SCENARIOS.contains(&rule.scenario),
                "budget rule references unknown scenario {}",
                rule.scenario
            );
        }
    }

    #[test]
    fn slugs_are_filesystem_safe() {
        let slug = label().slug();
        assert_eq!(slug, "xcb-glx-opengl-test-gpu-v1-eae0d9d2ea2e5ae5");
        assert!(
            slug.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        );
    }

    #[test]
    fn every_exact_label_field_contributes_to_the_baseline_name() {
        let original = label();
        for field in 0..8 {
            let mut changed = original.clone();
            let target = match field {
                0 => &mut changed.cpu,
                1 => &mut changed.gpu,
                2 => &mut changed.driver,
                3 => &mut changed.kernel,
                4 => &mut changed.backend,
                5 => &mut changed.renderer_api,
                6 => &mut changed.resolution,
                _ => &mut changed.config_fingerprint,
            };
            target.push('X');
            assert_ne!(original.slug(), changed.slug());
        }
        let mut long_gpu = original.clone();
        long_gpu.gpu = "a".repeat(80);
        let mut tail = long_gpu.clone();
        tail.gpu.push('b');
        assert_ne!(long_gpu.slug(), tail.slug());
        let mut case = original.clone();
        case.backend = original.backend.to_uppercase();
        assert_ne!(original.slug(), case.slug());
    }

    #[test]
    fn label_fingerprint_frames_field_boundaries() {
        let mut left = label();
        left.cpu = "ab".into();
        left.gpu = "c".into();
        let mut right = left.clone();
        right.cpu = "a".into();
        right.gpu = "bc".into();
        // Compare just the fingerprint: readable prefixes also differ here.
        let a = left.slug();
        let b = right.slug();
        assert_ne!(a.rsplit('-').next(), b.rsplit('-').next());
    }

    #[test]
    fn label_fingerprint_uses_utf8_bytes_and_byte_lengths() {
        let mut unicode = label();
        unicode.cpu = "处理器 Ω".into();
        unicode.gpu = "显卡🙂".into();
        unicode.driver = "驱动".into();
        assert_eq!(unicode.slug(), "xcb-glx-opengl--v1-f28a794c63bc9d17");
    }

    #[test]
    fn readable_slug_prefixes_are_bounded_and_cannot_form_paths() {
        let mut unusual = label();
        unusual.backend = "/../a B_".repeat(100);
        unusual.renderer_api = "\\\\x/y/中文".repeat(100);
        unusual.gpu = "long GPU name".repeat(100);
        let slug = unusual.slug();
        assert!(slug.len() <= 94);
        assert!(
            slug.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
        unusual.backend.clear();
        unusual.renderer_api.clear();
        unusual.gpu.clear();
        assert_eq!(unusual.slug(), "---v1-0c1fc7a66cd4ff80");
    }
}
