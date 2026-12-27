//! Semantic trajectory diffing and CI regression checks for recorded cassettes.
//!
//! [`diff_cassettes`] aligns baseline and candidate interactions with scored
//! longest common subsequence matching over semantic step keys, then compares
//! models, tool calls, tokens, cost, latency, and errors. [`DiffThresholds`]
//! turns those deltas into a pass/fail [`TrajectoryDiff`] suitable for CI gating.

use serde::{Deserialize, Serialize};

use crate::cassette::{Cassette, Interaction, SemanticStep};
use crate::pricing::PricingCatalog;

/// Cost comparisons treat values within this absolute USD epsilon as equal.
const COST_EPSILON_USD: f64 = 1e-12;

/// CI gates applied after a trajectory diff is computed.
///
/// Numeric limits are optional. A `None` value disables that check. Boolean
/// flags default to `false`, so [`DiffThresholds::default`] reports deltas
/// without failing the run.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiffThresholds {
    /// Maximum allowed cost increase in USD (`candidate - baseline`).
    pub max_cost_delta_usd: Option<f64>,
    /// Maximum allowed cost increase as a percentage of baseline cost.
    pub max_cost_increase_pct: Option<f64>,
    /// Maximum allowed increase in interaction count.
    pub max_step_delta: Option<i64>,
    /// Maximum allowed increase in total tokens.
    pub max_token_delta: Option<i64>,
    /// Maximum allowed increase in total duration, in milliseconds.
    pub max_latency_delta_ms: Option<i64>,
    /// Fail when the ordered tool-call name sequences differ.
    pub fail_on_tool_drift: bool,
    /// Fail when the ordered LLM model sequences differ.
    pub fail_on_model_change: bool,
    /// Fail when the candidate introduces one or more new errors.
    pub fail_on_new_errors: bool,
}

/// Classification of one aligned trajectory step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepChangeKind {
    /// Baseline and candidate steps match on compared semantic fields.
    Unchanged,
    /// Step exists only in the candidate trajectory.
    Added,
    /// Step exists only in the baseline trajectory.
    Removed,
    /// Aligned steps differ in tokens, cost, latency, status, or other fields.
    Modified,
    /// Aligned steps invoke different tool names.
    ToolCallChanged,
    /// Aligned LLM steps use different models.
    ModelChanged,
    /// Candidate step is an error and the baseline step was not.
    ErrorIntroduced,
    /// Baseline step was an error and the candidate step is not.
    ErrorResolved,
}

/// Severity of a CI regression produced by [`DiffThresholds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegressionSeverity {
    /// Informational finding that does not fail the run.
    Warning,
    /// Threshold or flag breach that fails the run.
    Error,
}

/// One CI gating failure or warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Regression {
    /// Stable rule identifier, such as `max_cost_delta_usd`.
    pub rule: String,
    /// Human-readable explanation of the breach.
    pub message: String,
    /// Whether this finding fails CI.
    pub severity: RegressionSeverity,
}

/// Per-step comparison produced by sequence alignment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepDiff {
    /// Index in the baseline cassette, when the step exists there.
    pub baseline_index: Option<usize>,
    /// Index in the candidate cassette, when the step exists there.
    pub candidate_index: Option<usize>,
    /// Semantic classification of this aligned pair or unmatched step.
    pub kind: StepChangeKind,
    /// Short description of the change for formatters and logs.
    pub summary: String,
    /// Model on the baseline step, when the step is an LLM call.
    pub model_before: Option<String>,
    /// Model on the candidate step, when the step is an LLM call.
    pub model_after: Option<String>,
    /// Tool names invoked by the baseline step.
    pub tool_names_before: Vec<String>,
    /// Tool names invoked by the candidate step.
    pub tool_names_after: Vec<String>,
    /// Candidate tokens minus baseline tokens, when either step reports usage.
    pub token_delta: Option<i64>,
    /// Candidate cost minus baseline cost, when either step has a cost.
    pub cost_delta_usd: Option<f64>,
    /// Candidate duration minus baseline duration, in milliseconds.
    pub latency_delta_ms: Option<i64>,
    /// HTTP status of the baseline response.
    pub status_before: Option<u16>,
    /// HTTP status of the candidate response.
    pub status_after: Option<u16>,
    /// Whether the baseline step is classified as an error.
    pub error_before: Option<bool>,
    /// Whether the candidate step is classified as an error.
    pub error_after: Option<bool>,
}

/// Full semantic comparison of two cassette trajectories.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryDiff {
    /// [`crate::cassette::CassetteMetadata::name`] of the baseline cassette.
    pub baseline_name: String,
    /// [`crate::cassette::CassetteMetadata::name`] of the candidate cassette.
    pub candidate_name: String,
    /// Interaction count in the baseline cassette.
    pub baseline_steps: usize,
    /// Interaction count in the candidate cassette.
    pub candidate_steps: usize,
    /// `candidate_steps - baseline_steps`.
    pub step_delta: i64,
    /// Total tokens recorded on baseline LLM steps.
    pub baseline_tokens: i64,
    /// Total tokens recorded on candidate LLM steps.
    pub candidate_tokens: i64,
    /// `candidate_tokens - baseline_tokens`.
    pub token_delta: i64,
    /// Estimated baseline cost in USD.
    pub baseline_cost_usd: f64,
    /// Estimated candidate cost in USD.
    pub candidate_cost_usd: f64,
    /// `candidate_cost_usd - baseline_cost_usd`.
    pub cost_delta_usd: f64,
    /// Cost increase as a percentage of baseline cost, or `None` when baseline cost is 0.
    pub cost_delta_pct: Option<f64>,
    /// Sum of baseline interaction durations, in milliseconds.
    pub baseline_duration_ms: i64,
    /// Sum of candidate interaction durations, in milliseconds.
    pub candidate_duration_ms: i64,
    /// `candidate_duration_ms - baseline_duration_ms`.
    pub duration_delta_ms: i64,
    /// Ordered tool names invoked by the baseline trajectory.
    pub tool_sequence_baseline: Vec<String>,
    /// Ordered tool names invoked by the candidate trajectory.
    pub tool_sequence_candidate: Vec<String>,
    /// `true` when the tool name sequences differ.
    pub tool_drift: bool,
    /// Ordered LLM models used by the baseline trajectory.
    pub models_baseline: Vec<String>,
    /// Ordered LLM models used by the candidate trajectory.
    pub models_candidate: Vec<String>,
    /// `true` when the model sequences differ.
    pub model_changed: bool,
    /// Count of errors present in the candidate trajectory and absent from baseline.
    pub new_errors: usize,
    /// Count of baseline errors that are absent from the candidate trajectory.
    pub resolved_errors: usize,
    /// Aligned per-step diffs, including added and removed steps.
    pub step_diffs: Vec<StepDiff>,
    /// Threshold and flag breaches produced by the supplied [`DiffThresholds`].
    pub regressions: Vec<Regression>,
    /// `true` when no error-severity regressions were recorded.
    pub passed: bool,
}

/// Compare `baseline` and `candidate` and apply `thresholds` for CI gating.
///
/// Interactions are aligned with scored longest-common-subsequence matching
/// over semantic keys (step kind, request path, and MCP method). Compatible
/// pairs receive extra weight when models and tool names also agree, so an
/// inserted call does not steal a later identical key. Matched pairs are then
/// classified by model, tool names, tokens, cost, latency, and error status.
/// Costs use a stored LLM `cost_usd` when present, otherwise
/// [`PricingCatalog::estimate_cost_usd`].
pub fn diff_cassettes(
    baseline: &Cassette,
    candidate: &Cassette,
    thresholds: &DiffThresholds,
) -> TrajectoryDiff {
    let pricing = PricingCatalog::new();
    let baseline_views: Vec<StepView> = baseline
        .interactions
        .iter()
        .map(|interaction| StepView::from_interaction(interaction, &pricing))
        .collect();
    let candidate_views: Vec<StepView> = candidate
        .interactions
        .iter()
        .map(|interaction| StepView::from_interaction(interaction, &pricing))
        .collect();

    let step_diffs = align_steps(&baseline_views, &candidate_views);
    let (new_errors, resolved_errors) = count_error_changes(&step_diffs);

    let baseline_tokens = sum_tokens(&baseline_views);
    let candidate_tokens = sum_tokens(&candidate_views);
    let baseline_cost_usd = sum_cost(&baseline_views);
    let candidate_cost_usd = sum_cost(&candidate_views);
    let cost_delta_usd = candidate_cost_usd - baseline_cost_usd;
    let cost_delta_pct = cost_increase_pct(baseline_cost_usd, cost_delta_usd);

    let baseline_duration_ms = sum_duration(&baseline_views);
    let candidate_duration_ms = sum_duration(&candidate_views);

    let tool_sequence_baseline = tool_sequence(&baseline_views);
    let tool_sequence_candidate = tool_sequence(&candidate_views);
    let tool_drift = tool_sequence_baseline != tool_sequence_candidate;

    let models_baseline = model_sequence(&baseline_views);
    let models_candidate = model_sequence(&candidate_views);
    let model_changed = models_baseline != models_candidate;

    let mut diff = TrajectoryDiff {
        baseline_name: baseline.metadata.name.clone(),
        candidate_name: candidate.metadata.name.clone(),
        baseline_steps: baseline_views.len(),
        candidate_steps: candidate_views.len(),
        step_delta: signed_delta_usize(candidate_views.len(), baseline_views.len()),
        baseline_tokens,
        candidate_tokens,
        token_delta: candidate_tokens - baseline_tokens,
        baseline_cost_usd,
        candidate_cost_usd,
        cost_delta_usd,
        cost_delta_pct,
        baseline_duration_ms,
        candidate_duration_ms,
        duration_delta_ms: candidate_duration_ms - baseline_duration_ms,
        tool_sequence_baseline,
        tool_sequence_candidate,
        tool_drift,
        models_baseline,
        models_candidate,
        model_changed,
        new_errors,
        resolved_errors,
        step_diffs,
        regressions: Vec::new(),
        passed: true,
    };

    diff.regressions = evaluate_thresholds(&diff, thresholds);
    diff.passed = diff
        .regressions
        .iter()
        .all(|regression| regression.severity != RegressionSeverity::Error);
    diff
}

#[derive(Debug, Clone)]
struct StepView {
    index: usize,
    alignment_key: String,
    label: String,
    model: Option<String>,
    tool_names: Vec<String>,
    tokens: Option<u64>,
    cost_usd: Option<f64>,
    duration_ms: u64,
    status: u16,
    is_error: bool,
}

impl StepView {
    fn from_interaction(interaction: &Interaction, pricing: &PricingCatalog) -> Self {
        let (alignment_key, label, model, tool_names, tokens, cost_usd, semantic_error) =
            match &interaction.semantic {
                Some(SemanticStep::LlmCall(step)) => {
                    let tool_names = step
                        .tool_calls
                        .iter()
                        .map(|call| call.name.clone())
                        .collect::<Vec<_>>();
                    let tokens = step.usage.as_ref().map(token_total);
                    let cost_usd = step.cost_usd.or_else(|| {
                        step.usage
                            .as_ref()
                            .and_then(|usage| pricing.estimate_cost_usd(&step.model, usage))
                    });
                    (
                        format!(
                            "llm:{}:{}",
                            interaction.request.method, interaction.request.path
                        ),
                        format!("llm {}", step.model),
                        Some(step.model.clone()),
                        tool_names,
                        tokens,
                        cost_usd,
                        false,
                    )
                }
                Some(SemanticStep::McpCall(step)) => {
                    let tool_names = step.tool_name.iter().cloned().collect::<Vec<_>>();
                    (
                        format!("mcp:{}", step.method),
                        match &step.tool_name {
                            Some(name) => format!("mcp {} {name}", step.method),
                            None => format!("mcp {}", step.method),
                        },
                        None,
                        tool_names,
                        None,
                        None,
                        step.is_error,
                    )
                }
                Some(SemanticStep::HttpCall { description }) => (
                    format!(
                        "http:{}:{}",
                        interaction.request.method, interaction.request.path
                    ),
                    format!("http {description}"),
                    None,
                    Vec::new(),
                    None,
                    None,
                    false,
                ),
                None => (
                    format!(
                        "raw:{}:{}",
                        interaction.request.method, interaction.request.path
                    ),
                    format!(
                        "{} {}",
                        interaction.request.method, interaction.request.path
                    ),
                    None,
                    Vec::new(),
                    None,
                    None,
                    false,
                ),
            };

        let is_error = semantic_error || interaction.response.status >= 400;
        Self {
            index: interaction.index,
            alignment_key,
            label,
            model,
            tool_names,
            tokens,
            cost_usd,
            duration_ms: interaction.duration_ms,
            status: interaction.response.status,
            is_error,
        }
    }
}

fn token_total(usage: &crate::pricing::TokenUsage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.input_tokens.saturating_add(usage.output_tokens)
    }
}

fn align_steps(baseline: &[StepView], candidate: &[StepView]) -> Vec<StepDiff> {
    let ops = align_sequence(baseline, candidate);
    ops.into_iter()
        .map(|op| match op {
            AlignOp::Match {
                baseline: baseline_idx,
                candidate: candidate_idx,
            } => compare_matched(&baseline[baseline_idx], &candidate[candidate_idx]),
            AlignOp::Removed {
                baseline: baseline_idx,
            } => removed_step(&baseline[baseline_idx]),
            AlignOp::Added {
                candidate: candidate_idx,
            } => added_step(&candidate[candidate_idx]),
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum AlignOp {
    Match { baseline: usize, candidate: usize },
    Removed { baseline: usize },
    Added { candidate: usize },
}

fn align_sequence(baseline: &[StepView], candidate: &[StepView]) -> Vec<AlignOp> {
    const GAP: i32 = -1;
    const NEG_INF: i32 = i32::MIN / 4;

    let rows = baseline.len();
    let cols = candidate.len();
    let mut score = vec![vec![NEG_INF; cols + 1]; rows + 1];
    score[0][0] = 0;
    for i in 1..=rows {
        score[i][0] = score[i - 1][0] + GAP;
    }
    for j in 1..=cols {
        score[0][j] = score[0][j - 1] + GAP;
    }

    for i in 1..=rows {
        for j in 1..=cols {
            let diag = match_score(&baseline[i - 1], &candidate[j - 1])
                .map(|matched| score[i - 1][j - 1] + matched)
                .unwrap_or(NEG_INF);
            let delete = score[i - 1][j] + GAP;
            let insert = score[i][j - 1] + GAP;
            score[i][j] = diag.max(delete).max(insert);
        }
    }

    let mut ops = Vec::new();
    let mut i = rows;
    let mut j = cols;
    while i > 0 || j > 0 {
        let matched = if i > 0 && j > 0 {
            match_score(&baseline[i - 1], &candidate[j - 1])
                .map(|value| score[i - 1][j - 1] + value)
        } else {
            None
        };
        if i > 0 && j > 0 && matched == Some(score[i][j]) {
            ops.push(AlignOp::Match {
                baseline: i - 1,
                candidate: j - 1,
            });
            i -= 1;
            j -= 1;
        } else if j > 0 && (i == 0 || score[i][j] == score[i][j - 1] + GAP) {
            ops.push(AlignOp::Added { candidate: j - 1 });
            j -= 1;
        } else {
            ops.push(AlignOp::Removed { baseline: i - 1 });
            i -= 1;
        }
    }
    ops.reverse();
    ops
}

fn match_score(baseline: &StepView, candidate: &StepView) -> Option<i32> {
    if baseline.alignment_key != candidate.alignment_key {
        return None;
    }
    let mut score = 4;
    if baseline.model == candidate.model {
        score += 2;
    }
    if baseline.tool_names == candidate.tool_names {
        score += 1;
    }
    if baseline.is_error == candidate.is_error {
        score += 1;
    }
    Some(score)
}

fn compare_matched(baseline: &StepView, candidate: &StepView) -> StepDiff {
    let kind = classify_match(baseline, candidate);
    StepDiff {
        baseline_index: Some(baseline.index),
        candidate_index: Some(candidate.index),
        kind,
        summary: match_summary(kind, baseline, candidate),
        model_before: baseline.model.clone(),
        model_after: candidate.model.clone(),
        tool_names_before: baseline.tool_names.clone(),
        tool_names_after: candidate.tool_names.clone(),
        token_delta: optional_delta(candidate.tokens, baseline.tokens),
        cost_delta_usd: optional_cost_delta(candidate.cost_usd, baseline.cost_usd),
        latency_delta_ms: Some(signed_delta_u64(
            candidate.duration_ms,
            baseline.duration_ms,
        )),
        status_before: Some(baseline.status),
        status_after: Some(candidate.status),
        error_before: Some(baseline.is_error),
        error_after: Some(candidate.is_error),
    }
}

fn classify_match(baseline: &StepView, candidate: &StepView) -> StepChangeKind {
    if !baseline.is_error && candidate.is_error {
        return StepChangeKind::ErrorIntroduced;
    }
    if baseline.is_error && !candidate.is_error {
        return StepChangeKind::ErrorResolved;
    }
    if baseline.model != candidate.model {
        return StepChangeKind::ModelChanged;
    }
    if baseline.tool_names != candidate.tool_names {
        return StepChangeKind::ToolCallChanged;
    }
    if fields_modified(baseline, candidate) {
        return StepChangeKind::Modified;
    }
    StepChangeKind::Unchanged
}

fn fields_modified(baseline: &StepView, candidate: &StepView) -> bool {
    baseline.tokens != candidate.tokens
        || !costs_equal(baseline.cost_usd, candidate.cost_usd)
        || baseline.duration_ms != candidate.duration_ms
        || baseline.status != candidate.status
        || baseline.label != candidate.label
}

fn costs_equal(left: Option<f64>, right: Option<f64>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => (a - b).abs() <= COST_EPSILON_USD,
        _ => false,
    }
}

fn match_summary(kind: StepChangeKind, baseline: &StepView, candidate: &StepView) -> String {
    match kind {
        StepChangeKind::Unchanged => {
            format!("step {} unchanged ({})", baseline.index, baseline.label)
        }
        StepChangeKind::Modified => {
            format!("step {} modified ({})", baseline.index, candidate.label)
        }
        StepChangeKind::ToolCallChanged => format!(
            "step {} tool calls changed ({} -> {})",
            baseline.index,
            join_or_none(&baseline.tool_names),
            join_or_none(&candidate.tool_names)
        ),
        StepChangeKind::ModelChanged => format!(
            "step {} model changed ({} -> {})",
            baseline.index,
            baseline.model.as_deref().unwrap_or("none"),
            candidate.model.as_deref().unwrap_or("none")
        ),
        StepChangeKind::ErrorIntroduced => {
            format!(
                "step {} introduced an error ({})",
                candidate.index, candidate.label
            )
        }
        StepChangeKind::ErrorResolved => {
            format!(
                "step {} resolved an error ({})",
                candidate.index, candidate.label
            )
        }
        StepChangeKind::Added | StepChangeKind::Removed => {
            format!("step {} {:?}", baseline.index, kind)
        }
    }
}

fn added_step(candidate: &StepView) -> StepDiff {
    StepDiff {
        baseline_index: None,
        candidate_index: Some(candidate.index),
        kind: StepChangeKind::Added,
        summary: format!("step {} added ({})", candidate.index, candidate.label),
        model_before: None,
        model_after: candidate.model.clone(),
        tool_names_before: Vec::new(),
        tool_names_after: candidate.tool_names.clone(),
        token_delta: candidate.tokens.map(u64_to_i64),
        cost_delta_usd: candidate.cost_usd,
        latency_delta_ms: Some(u64_to_i64(candidate.duration_ms)),
        status_before: None,
        status_after: Some(candidate.status),
        error_before: None,
        error_after: Some(candidate.is_error),
    }
}

fn removed_step(baseline: &StepView) -> StepDiff {
    StepDiff {
        baseline_index: Some(baseline.index),
        candidate_index: None,
        kind: StepChangeKind::Removed,
        summary: format!("step {} removed ({})", baseline.index, baseline.label),
        model_before: baseline.model.clone(),
        model_after: None,
        tool_names_before: baseline.tool_names.clone(),
        tool_names_after: Vec::new(),
        token_delta: baseline.tokens.map(|tokens| -u64_to_i64(tokens)),
        cost_delta_usd: baseline.cost_usd.map(|cost| -cost),
        latency_delta_ms: Some(-u64_to_i64(baseline.duration_ms)),
        status_before: Some(baseline.status),
        status_after: None,
        error_before: Some(baseline.is_error),
        error_after: None,
    }
}

fn count_error_changes(step_diffs: &[StepDiff]) -> (usize, usize) {
    let mut new_errors = 0;
    let mut resolved_errors = 0;
    for step in step_diffs {
        match step.kind {
            StepChangeKind::Added if step.error_after == Some(true) => new_errors += 1,
            StepChangeKind::Removed if step.error_before == Some(true) => resolved_errors += 1,
            _ => {
                let before = step.error_before.unwrap_or(false);
                let after = step.error_after.unwrap_or(false);
                if !before && after {
                    new_errors += 1;
                } else if before && !after && step.candidate_index.is_some() {
                    resolved_errors += 1;
                }
            }
        }
    }
    (new_errors, resolved_errors)
}

fn evaluate_thresholds(diff: &TrajectoryDiff, thresholds: &DiffThresholds) -> Vec<Regression> {
    let mut regressions = Vec::new();

    if let Some(limit) = thresholds.max_cost_delta_usd {
        if diff.cost_delta_usd > limit {
            regressions.push(error_regression(
                "max_cost_delta_usd",
                format!(
                    "cost delta ${:.6} exceeds limit ${:.6}",
                    diff.cost_delta_usd, limit
                ),
            ));
        }
    }

    if let Some(limit) = thresholds.max_cost_increase_pct {
        let breached = match diff.cost_delta_pct {
            Some(pct) => pct > limit,
            None => diff.baseline_cost_usd == 0.0 && diff.candidate_cost_usd > 0.0,
        };
        if breached {
            let pct_text = diff
                .cost_delta_pct
                .map(|pct| format!("{pct:.4}%"))
                .unwrap_or_else(|| "undefined (baseline cost is 0)".to_string());
            regressions.push(error_regression(
                "max_cost_increase_pct",
                format!("cost increase {pct_text} exceeds limit {limit:.4}%"),
            ));
        }
    }

    if let Some(limit) = thresholds.max_step_delta {
        if diff.step_delta > limit {
            regressions.push(error_regression(
                "max_step_delta",
                format!("step delta {} exceeds limit {limit}", diff.step_delta),
            ));
        }
    }

    if let Some(limit) = thresholds.max_token_delta {
        if diff.token_delta > limit {
            regressions.push(error_regression(
                "max_token_delta",
                format!("token delta {} exceeds limit {limit}", diff.token_delta),
            ));
        }
    }

    if let Some(limit) = thresholds.max_latency_delta_ms {
        if diff.duration_delta_ms > limit {
            regressions.push(error_regression(
                "max_latency_delta_ms",
                format!(
                    "latency delta {}ms exceeds limit {limit}ms",
                    diff.duration_delta_ms
                ),
            ));
        }
    }

    if thresholds.fail_on_tool_drift && diff.tool_drift {
        regressions.push(error_regression(
            "fail_on_tool_drift",
            format!(
                "tool sequence drifted ({} -> {})",
                join_or_none(&diff.tool_sequence_baseline),
                join_or_none(&diff.tool_sequence_candidate)
            ),
        ));
    }

    if thresholds.fail_on_model_change && diff.model_changed {
        regressions.push(error_regression(
            "fail_on_model_change",
            format!(
                "model sequence changed ({} -> {})",
                join_or_none(&diff.models_baseline),
                join_or_none(&diff.models_candidate)
            ),
        ));
    }

    if thresholds.fail_on_new_errors && diff.new_errors > 0 {
        regressions.push(error_regression(
            "fail_on_new_errors",
            format!("candidate introduced {} new error(s)", diff.new_errors),
        ));
    }

    regressions
}

fn error_regression(rule: &str, message: String) -> Regression {
    Regression {
        rule: rule.to_string(),
        message,
        severity: RegressionSeverity::Error,
    }
}

fn sum_tokens(views: &[StepView]) -> i64 {
    views
        .iter()
        .filter_map(|view| view.tokens)
        .map(u64_to_i64)
        .fold(0i64, i64::saturating_add)
}

fn sum_cost(views: &[StepView]) -> f64 {
    views.iter().filter_map(|view| view.cost_usd).sum()
}

fn sum_duration(views: &[StepView]) -> i64 {
    views
        .iter()
        .map(|view| u64_to_i64(view.duration_ms))
        .fold(0i64, i64::saturating_add)
}

fn tool_sequence(views: &[StepView]) -> Vec<String> {
    views
        .iter()
        .flat_map(|view| view.tool_names.iter().cloned())
        .collect()
}

fn model_sequence(views: &[StepView]) -> Vec<String> {
    views.iter().filter_map(|view| view.model.clone()).collect()
}

fn cost_increase_pct(baseline_cost_usd: f64, cost_delta_usd: f64) -> Option<f64> {
    if baseline_cost_usd.abs() <= COST_EPSILON_USD {
        None
    } else {
        Some((cost_delta_usd / baseline_cost_usd) * 100.0)
    }
}

fn optional_delta(candidate: Option<u64>, baseline: Option<u64>) -> Option<i64> {
    match (candidate, baseline) {
        (None, None) => None,
        (candidate, baseline) => {
            Some(candidate.map(u64_to_i64).unwrap_or(0) - baseline.map(u64_to_i64).unwrap_or(0))
        }
    }
}

fn optional_cost_delta(candidate: Option<f64>, baseline: Option<f64>) -> Option<f64> {
    match (candidate, baseline) {
        (None, None) => None,
        (candidate, baseline) => Some(candidate.unwrap_or(0.0) - baseline.unwrap_or(0.0)),
    }
}

fn signed_delta_u64(candidate: u64, baseline: u64) -> i64 {
    u64_to_i64(candidate) - u64_to_i64(baseline)
}

fn signed_delta_usize(candidate: usize, baseline: usize) -> i64 {
    let candidate = u64::try_from(candidate).unwrap_or(u64::MAX);
    let baseline = u64::try_from(baseline).unwrap_or(u64::MAX);
    signed_delta_u64(candidate, baseline)
}

fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn join_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "none".to_string()
    } else {
        values.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cassette::{
        BodyPayload, Cassette, Interaction, LlmStep, McpStep, Provider, RecordedRequest,
        RecordedResponse, SemanticStep, ToolCall,
    };
    use crate::pricing::TokenUsage;
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: 0,
            total_tokens: input + output,
        }
    }

    fn request(path: &str) -> RecordedRequest {
        RecordedRequest {
            method: "POST".into(),
            url: format!("https://api.example.test{path}"),
            path: path.into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        }
    }

    fn response(status: u16) -> RecordedResponse {
        RecordedResponse {
            status,
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
            sse_events: None,
        }
    }

    fn llm_step(
        index: usize,
        model: &str,
        tools: &[&str],
        tokens: TokenUsage,
        cost_usd: Option<f64>,
        duration_ms: u64,
        status: u16,
    ) -> Interaction {
        Interaction {
            index,
            id: format!("llm-{index}"),
            timestamp: Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap(),
            offset_ms: index as u64 * 10,
            duration_ms,
            provider: Provider::OpenAi,
            request: request("/v1/chat/completions"),
            response: response(status),
            semantic: Some(SemanticStep::LlmCall(LlmStep {
                provider: Provider::OpenAi,
                model: model.into(),
                system_prompt: None,
                messages_count: 1,
                tool_definitions: tools.iter().map(|name| (*name).to_string()).collect(),
                tool_calls: tools
                    .iter()
                    .map(|name| ToolCall {
                        id: None,
                        name: (*name).into(),
                        arguments: json!({}),
                    })
                    .collect(),
                output_text: Some("ok".into()),
                finish_reason: Some("stop".into()),
                usage: Some(tokens),
                cost_usd,
                streaming: false,
            })),
        }
    }

    fn mcp_step(index: usize, tool_name: &str, is_error: bool, duration_ms: u64) -> Interaction {
        Interaction {
            index,
            id: format!("mcp-{index}"),
            timestamp: Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap(),
            offset_ms: index as u64 * 10,
            duration_ms,
            provider: Provider::Mcp,
            request: request("/mcp"),
            response: response(if is_error { 500 } else { 200 }),
            semantic: Some(SemanticStep::McpCall(McpStep {
                method: "tools/call".into(),
                jsonrpc_id: Some(json!(1)),
                tool_name: Some(tool_name.into()),
                arguments: Some(json!({})),
                is_error,
                result_preview: None,
            })),
        }
    }

    fn cassette(name: &str, interactions: Vec<Interaction>) -> Cassette {
        let mut cassette = Cassette::new(name, vec!["agent".into()]);
        cassette.metadata.id = format!("{name}-id");
        for interaction in interactions {
            cassette.push_interaction(interaction);
        }
        cassette.recompute_summary(&PricingCatalog::new());
        cassette
    }

    fn baseline_run() -> Cassette {
        cassette(
            "baseline",
            vec![
                llm_step(
                    0,
                    "gpt-4o",
                    &["lookup"],
                    usage(100, 20),
                    Some(0.010),
                    40,
                    200,
                ),
                mcp_step(1, "lookup", false, 8),
                llm_step(2, "gpt-4o", &[], usage(80, 10), Some(0.006), 30, 200),
            ],
        )
    }

    fn assert_cost_eq(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "cost {actual} != expected {expected}"
        );
    }

    #[test]
    fn identical_cassettes_are_unchanged_and_pass() {
        let baseline = baseline_run();
        let candidate = baseline.clone();
        let diff = diff_cassettes(&baseline, &candidate, &DiffThresholds::default());

        assert_eq!(diff.baseline_name, "baseline");
        assert_eq!(diff.candidate_name, "baseline");
        assert_eq!(diff.baseline_steps, 3);
        assert_eq!(diff.candidate_steps, 3);
        assert_eq!(diff.step_delta, 0);
        assert_eq!(diff.token_delta, 0);
        assert_cost_eq(diff.cost_delta_usd, 0.0);
        assert_eq!(diff.cost_delta_pct, Some(0.0));
        assert_eq!(diff.duration_delta_ms, 0);
        assert!(!diff.tool_drift);
        assert!(!diff.model_changed);
        assert_eq!(diff.new_errors, 0);
        assert_eq!(diff.resolved_errors, 0);
        assert!(diff
            .step_diffs
            .iter()
            .all(|step| step.kind == StepChangeKind::Unchanged));
        assert!(diff.regressions.is_empty());
        assert!(diff.passed);
        assert_eq!(
            diff.tool_sequence_baseline,
            vec!["lookup".to_string(), "lookup".to_string()]
        );
        assert_eq!(
            diff.models_baseline,
            vec!["gpt-4o".to_string(), "gpt-4o".to_string()]
        );
    }

    #[test]
    fn added_and_removed_steps_are_aligned() {
        let baseline = baseline_run();
        let added = cassette(
            "added",
            vec![
                llm_step(
                    0,
                    "gpt-4o",
                    &["lookup"],
                    usage(100, 20),
                    Some(0.010),
                    40,
                    200,
                ),
                mcp_step(1, "lookup", false, 8),
                llm_step(2, "gpt-4o", &[], usage(80, 10), Some(0.006), 30, 200),
                llm_step(3, "gpt-4o-mini", &[], usage(10, 4), Some(0.001), 12, 200),
            ],
        );
        let added_diff = diff_cassettes(&baseline, &added, &DiffThresholds::default());
        assert_eq!(added_diff.step_delta, 1);
        assert_eq!(
            added_diff
                .step_diffs
                .iter()
                .filter(|step| step.kind == StepChangeKind::Added)
                .count(),
            1
        );
        assert_eq!(
            added_diff.step_diffs.last().unwrap().kind,
            StepChangeKind::Added
        );

        let removed = cassette(
            "removed",
            vec![llm_step(
                0,
                "gpt-4o",
                &["lookup"],
                usage(100, 20),
                Some(0.010),
                40,
                200,
            )],
        );
        let removed_diff = diff_cassettes(&baseline, &removed, &DiffThresholds::default());
        assert_eq!(removed_diff.step_delta, -2);
        assert_eq!(
            removed_diff
                .step_diffs
                .iter()
                .filter(|step| step.kind == StepChangeKind::Removed)
                .count(),
            2
        );
    }

    #[test]
    fn inserted_step_in_the_middle_uses_lcs_alignment() {
        let baseline = baseline_run();
        let candidate = cassette(
            "inserted",
            vec![
                llm_step(
                    0,
                    "gpt-4o",
                    &["lookup"],
                    usage(100, 20),
                    Some(0.010),
                    40,
                    200,
                ),
                mcp_step(1, "search", false, 5),
                mcp_step(2, "lookup", false, 8),
                llm_step(3, "gpt-4o", &[], usage(80, 10), Some(0.006), 30, 200),
            ],
        );
        let diff = diff_cassettes(&baseline, &candidate, &DiffThresholds::default());
        let kinds: Vec<_> = diff.step_diffs.iter().map(|step| step.kind).collect();
        assert_eq!(
            kinds,
            vec![
                StepChangeKind::Unchanged,
                StepChangeKind::Added,
                StepChangeKind::Unchanged,
                StepChangeKind::Unchanged
            ]
        );
        assert!(diff.tool_drift);
        assert_eq!(
            diff.tool_sequence_candidate,
            vec![
                "lookup".to_string(),
                "search".to_string(),
                "lookup".to_string()
            ]
        );
    }

    #[test]
    fn tool_call_drift_is_detected_and_can_fail_ci() {
        let baseline = baseline_run();
        let candidate = cassette(
            "tool-drift",
            vec![
                llm_step(
                    0,
                    "gpt-4o",
                    &["search"],
                    usage(100, 20),
                    Some(0.010),
                    40,
                    200,
                ),
                mcp_step(1, "search", false, 8),
                llm_step(2, "gpt-4o", &[], usage(80, 10), Some(0.006), 30, 200),
            ],
        );

        let permissive = diff_cassettes(&baseline, &candidate, &DiffThresholds::default());
        assert!(permissive.tool_drift);
        assert_eq!(
            permissive.step_diffs[0].kind,
            StepChangeKind::ToolCallChanged
        );
        assert_eq!(
            permissive.step_diffs[0].tool_names_before,
            vec!["lookup".to_string()]
        );
        assert_eq!(
            permissive.step_diffs[0].tool_names_after,
            vec!["search".to_string()]
        );
        assert!(permissive.passed);

        let gated = diff_cassettes(
            &baseline,
            &candidate,
            &DiffThresholds {
                fail_on_tool_drift: true,
                ..DiffThresholds::default()
            },
        );
        assert!(!gated.passed);
        assert_eq!(gated.regressions[0].rule, "fail_on_tool_drift");
        assert_eq!(gated.regressions[0].severity, RegressionSeverity::Error);
    }

    #[test]
    fn model_change_is_detected_and_can_fail_ci() {
        let baseline = baseline_run();
        let candidate = cassette(
            "model-change",
            vec![
                llm_step(
                    0,
                    "gpt-4o-mini",
                    &["lookup"],
                    usage(100, 20),
                    Some(0.002),
                    40,
                    200,
                ),
                mcp_step(1, "lookup", false, 8),
                llm_step(2, "gpt-4o-mini", &[], usage(80, 10), Some(0.001), 30, 200),
            ],
        );

        let diff = diff_cassettes(
            &baseline,
            &candidate,
            &DiffThresholds {
                fail_on_model_change: true,
                ..DiffThresholds::default()
            },
        );
        assert!(diff.model_changed);
        assert_eq!(diff.step_diffs[0].kind, StepChangeKind::ModelChanged);
        assert_eq!(diff.step_diffs[0].model_before.as_deref(), Some("gpt-4o"));
        assert_eq!(
            diff.step_diffs[0].model_after.as_deref(),
            Some("gpt-4o-mini")
        );
        assert!(!diff.passed);
        assert!(diff
            .regressions
            .iter()
            .any(|regression| regression.rule == "fail_on_model_change"));
    }

    #[test]
    fn cost_token_and_latency_threshold_breaches_fail() {
        let baseline = baseline_run();
        let candidate = cassette(
            "heavier",
            vec![
                llm_step(
                    0,
                    "gpt-4o",
                    &["lookup"],
                    usage(400, 80),
                    Some(0.040),
                    90,
                    200,
                ),
                mcp_step(1, "lookup", false, 20),
                llm_step(2, "gpt-4o", &[], usage(200, 40), Some(0.020), 70, 200),
            ],
        );

        let diff = diff_cassettes(
            &baseline,
            &candidate,
            &DiffThresholds {
                max_cost_delta_usd: Some(0.01),
                max_cost_increase_pct: Some(50.0),
                max_token_delta: Some(10),
                max_latency_delta_ms: Some(5),
                max_step_delta: Some(0),
                ..DiffThresholds::default()
            },
        );

        assert!(diff.token_delta > 10);
        assert!(diff.cost_delta_usd > 0.01);
        assert!(diff.duration_delta_ms > 5);
        assert!(!diff.passed);
        let rules: Vec<_> = diff
            .regressions
            .iter()
            .map(|item| item.rule.as_str())
            .collect();
        assert!(rules.contains(&"max_cost_delta_usd"));
        assert!(rules.contains(&"max_cost_increase_pct"));
        assert!(rules.contains(&"max_token_delta"));
        assert!(rules.contains(&"max_latency_delta_ms"));
        assert_eq!(diff.step_diffs[0].kind, StepChangeKind::Modified);
        assert_eq!(diff.step_diffs[0].token_delta, Some(360));
        assert_cost_eq(diff.step_diffs[0].cost_delta_usd.unwrap(), 0.030);
        assert_eq!(diff.step_diffs[0].latency_delta_ms, Some(50));
    }

    #[test]
    fn new_and_resolved_errors_are_counted() {
        let baseline = cassette(
            "with-error",
            vec![
                llm_step(0, "gpt-4o", &[], usage(10, 4), Some(0.001), 10, 200),
                mcp_step(1, "lookup", true, 5),
            ],
        );
        let still_failing = cassette(
            "new-error",
            vec![
                llm_step(0, "gpt-4o", &[], usage(10, 4), Some(0.001), 10, 500),
                mcp_step(1, "lookup", true, 5),
            ],
        );
        let recovered = cassette(
            "resolved",
            vec![
                llm_step(0, "gpt-4o", &[], usage(10, 4), Some(0.001), 10, 200),
                mcp_step(1, "lookup", false, 5),
            ],
        );

        let introduced = diff_cassettes(
            &baseline,
            &still_failing,
            &DiffThresholds {
                fail_on_new_errors: true,
                ..DiffThresholds::default()
            },
        );
        assert_eq!(introduced.new_errors, 1);
        assert_eq!(introduced.resolved_errors, 0);
        assert_eq!(
            introduced.step_diffs[0].kind,
            StepChangeKind::ErrorIntroduced
        );
        assert_eq!(introduced.step_diffs[0].status_before, Some(200));
        assert_eq!(introduced.step_diffs[0].status_after, Some(500));
        assert!(!introduced.passed);

        let resolved = diff_cassettes(&baseline, &recovered, &DiffThresholds::default());
        assert_eq!(resolved.new_errors, 0);
        assert_eq!(resolved.resolved_errors, 1);
        assert_eq!(resolved.step_diffs[1].kind, StepChangeKind::ErrorResolved);
        assert!(resolved.passed);
    }

    #[test]
    fn added_error_step_counts_as_new_error() {
        let baseline = cassette(
            "ok",
            vec![llm_step(
                0,
                "gpt-4o",
                &[],
                usage(10, 4),
                Some(0.001),
                10,
                200,
            )],
        );
        let candidate = cassette(
            "ok-plus-error",
            vec![
                llm_step(0, "gpt-4o", &[], usage(10, 4), Some(0.001), 10, 200),
                mcp_step(1, "lookup", true, 4),
            ],
        );
        let diff = diff_cassettes(
            &baseline,
            &candidate,
            &DiffThresholds {
                fail_on_new_errors: true,
                ..DiffThresholds::default()
            },
        );
        assert_eq!(diff.new_errors, 1);
        assert!(!diff.passed);
    }

    #[test]
    fn cost_increase_from_zero_baseline_breaches_pct_limit() {
        let baseline = cassette(
            "free",
            vec![llm_step(
                0,
                "unknown-local-model",
                &[],
                usage(10, 4),
                None,
                10,
                200,
            )],
        );
        let candidate = cassette(
            "paid",
            vec![llm_step(
                0,
                "gpt-4o",
                &[],
                usage(10, 4),
                Some(0.002),
                10,
                200,
            )],
        );
        let diff = diff_cassettes(
            &baseline,
            &candidate,
            &DiffThresholds {
                max_cost_increase_pct: Some(10.0),
                fail_on_model_change: true,
                ..DiffThresholds::default()
            },
        );
        assert_eq!(diff.cost_delta_pct, None);
        assert!(!diff.passed);
        assert!(diff
            .regressions
            .iter()
            .any(|regression| regression.rule == "max_cost_increase_pct"));
    }

    #[test]
    fn trajectory_diff_round_trips_through_json() {
        let baseline = baseline_run();
        let candidate = cassette(
            "candidate",
            vec![
                llm_step(
                    0,
                    "gpt-4o",
                    &["lookup"],
                    usage(110, 20),
                    Some(0.011),
                    41,
                    200,
                ),
                mcp_step(1, "lookup", false, 8),
                llm_step(2, "gpt-4o", &[], usage(80, 10), Some(0.006), 30, 200),
            ],
        );
        let diff = diff_cassettes(&baseline, &candidate, &DiffThresholds::default());
        let json = serde_json::to_string(&diff).expect("serialize");
        let decoded: TrajectoryDiff = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, diff);

        let thresholds = DiffThresholds {
            max_cost_delta_usd: Some(0.05),
            fail_on_new_errors: true,
            ..DiffThresholds::default()
        };
        let encoded = serde_json::to_string(&thresholds).unwrap();
        let decoded_thresholds: DiffThresholds = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded_thresholds, thresholds);
        let partial: DiffThresholds = serde_json::from_str("{}").unwrap();
        assert_eq!(partial, DiffThresholds::default());
    }

    #[test]
    fn decreases_do_not_breach_increase_thresholds() {
        let baseline = baseline_run();
        let candidate = cassette(
            "cheaper",
            vec![
                llm_step(
                    0,
                    "gpt-4o",
                    &["lookup"],
                    usage(50, 10),
                    Some(0.004),
                    20,
                    200,
                ),
                mcp_step(1, "lookup", false, 4),
                llm_step(2, "gpt-4o", &[], usage(40, 5), Some(0.002), 10, 200),
            ],
        );
        let diff = diff_cassettes(
            &baseline,
            &candidate,
            &DiffThresholds {
                max_cost_delta_usd: Some(0.0),
                max_cost_increase_pct: Some(0.0),
                max_token_delta: Some(0),
                max_latency_delta_ms: Some(0),
                max_step_delta: Some(0),
                fail_on_tool_drift: true,
                fail_on_model_change: true,
                fail_on_new_errors: true,
            },
        );
        assert!(diff.cost_delta_usd < 0.0);
        assert!(diff.token_delta < 0);
        assert!(diff.duration_delta_ms < 0);
        assert!(diff.passed);
        assert!(diff.regressions.is_empty());
    }
}
