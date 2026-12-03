//! Offline promotion audit of an A1/B/A2 measurement triple.
//!
//! A1 and A2 bracket the candidate B with the unchanged baseline, so a shift between them is
//! drift, not effect. Each side is an `aba2-audit-receipt-v1` file of declared per-cell
//! measurements, or a verified capture root whose acquisition medians become the cells. The
//! report is a pure function of those bytes and the thresholds: exact rank arithmetic and a
//! fixed-seed bootstrap, with no clock and no network.
//!
//! The candidate is judged against the per-cell mean of A1 and A2, which cancels linear drift.
//! Promotion needs every gate at once: a paired bootstrap interval and a signed-rank test that
//! both exclude no change, the same direction against A1 and A2 separately, baseline drift
//! inside its thresholds and below half the gain, no differing output hash, and peak memory
//! inside its budget.

use crate::evidence;
use crate::model::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const RECEIPT_KIND: &str = "aba2-audit-receipt-v1";
const CAPTURE_METRIC: &str = "median_achieved_completion_tokens_per_second";
const MAX_CELLS: usize = 16_384;
const MAX_NAME_BYTES: usize = 128;
/// Keeps every sum and ratio of admitted values finite in binary64.
const VALUE_RANGE: std::ops::RangeInclusive<f64> = 1e-100..=1e100;
/// Largest byte count that binary64 and every JSON reader represent exactly.
const MAX_MEMORY_BYTES: u64 = 1 << 53;
const RESAMPLES: usize = 10_000;
const SEED: u64 = 20_261_202;
const CONFIDENCE: f64 = 0.95;
const ALPHA: f64 = 0.05;
/// Fewer moved cells than this cannot reach `ALPHA` in the two-sided signed-rank test.
const MIN_DECISIVE_CELLS: usize = 6;
/// Above this many moved cells the exact rank distribution yields to its normal approximation.
const EXACT_RANK_CELLS: usize = 256;
const SCOPE: &str = "Declared per-cell measurements audited offline. Receipt files are not verified execution, and a verdict is not causal attribution: cells are assumed exchangeable and independent, so correlated cells make the interval and p-values too narrow. Drift is judged on A1 against A2 only; nonlinear drift inside the B period is not observable.";

#[derive(clap::Args)]
pub struct Options {
    /// Baseline measured before the candidate: an audit receipt file or a capture root.
    a1: PathBuf,
    /// Candidate, in the same form.
    b: PathBuf,
    /// The unchanged baseline measured again after the candidate.
    a2: PathBuf,
    /// Baseline drift, in percent, above which the report carries DRIFT_WARN.
    #[arg(long, default_value_t = 1.5)]
    drift_warn_percent: f64,
    /// Baseline drift, in percent, above which the run is invalid (DRIFT_FAIL).
    #[arg(long, default_value_t = 3.0)]
    drift_fail_percent: f64,
    /// Peak-memory growth budget in decimal GB (10^9 bytes); unset reports growth ungated.
    #[arg(long)]
    max_mem_delta_gb: Option<f64>,
    /// Withhold promotion unless every cell has an output hash on A1, B and A2.
    #[arg(long)]
    require_parity: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    HigherIsBetter,
    LowerIsBetter,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptFile {
    version: u32,
    kind: String,
    metric: String,
    direction: Direction,
    peak_memory_bytes: Option<u64>,
    cells: Vec<CellFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CellFile {
    id: String,
    value: f64,
    output_sha256: Option<String>,
}

struct Receipt {
    source: &'static str,
    sha256: String,
    metric: String,
    direction: Direction,
    ids: Vec<String>,
    values: Vec<f64>,
    hashes: Vec<Option<String>>,
    peak_memory_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Verdict {
    Promote,
    HoldNoisy,
    RejectRegression,
    RejectParity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum DriftStatus {
    #[serde(rename = "DRIFT_OK")]
    Ok,
    #[serde(rename = "DRIFT_WARN")]
    Warn,
    #[serde(rename = "DRIFT_FAIL")]
    Fail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EffectStatus {
    Gain,
    Regression,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ParityStatus {
    ParityPass,
    /// Some cells lack a hash on A1, B or A2, so a difference could be hidden.
    ParityPartial,
    ParityUnavailable,
    /// The candidate matches A1, but A2 does not reproduce A1's output.
    BaselineParityFail,
    ParityFail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum MemoryStatus {
    #[serde(rename = "MEM_PASS")]
    Pass,
    #[serde(rename = "MEM_FAIL")]
    Fail,
    #[serde(rename = "MEM_NOT_GATED")]
    NotGated,
    #[serde(rename = "MEM_UNAVAILABLE")]
    Unavailable,
}

#[derive(Clone, Copy, Serialize)]
pub struct Summary {
    pub mean: f64,
    pub median: f64,
    pub p95: f64,
    pub p99: f64,
    pub geomean: f64,
}

#[derive(Serialize)]
pub struct Side {
    pub path: PathBuf,
    pub source: &'static str,
    pub sha256: String,
    pub peak_memory_bytes: Option<u64>,
    pub summary: Summary,
}

#[derive(Serialize)]
pub struct Drift {
    pub status: DriftStatus,
    /// A2 against A1, signed, in percent of A1.
    pub mean_percent: f64,
    pub median_percent: f64,
    pub p95_percent: f64,
    /// The larger magnitude of the mean and median drift; the thresholds judge this value.
    pub gating_percent: f64,
    pub warn_percent: f64,
    pub fail_percent: f64,
    pub exceeds_half_gain: bool,
}

#[derive(Serialize)]
pub struct Effect {
    pub status: EffectStatus,
    /// B against the per-cell mean of A1 and A2, in percent of that baseline, as measured.
    pub change_percent: Summary,
    /// The mean change with improvement positive, whichever way the metric points.
    pub gain_percent: f64,
    pub gain_against_a1_percent: f64,
    pub gain_against_a2_percent: f64,
    pub gain_interval_percent: [f64; 2],
    pub confidence_level: f64,
    pub bootstrap_resamples: usize,
    pub bootstrap_seed: u64,
    pub mean_cell_gain_percent: f64,
    pub median_cell_gain_percent: f64,
    pub cells_better: usize,
    pub cells_worse: usize,
    pub cells_tied: usize,
    pub sign_test_p: f64,
    pub signed_rank_p: f64,
    pub signed_rank_method: &'static str,
    pub alpha: f64,
}

#[derive(Serialize)]
pub struct Mismatch {
    pub index: usize,
    pub cell: String,
    pub a1_sha256: String,
    pub other_sha256: String,
}

#[derive(Serialize)]
pub struct Parity {
    pub status: ParityStatus,
    pub total: usize,
    /// Cells hashed on both A1 and B.
    pub compared: usize,
    pub matched: usize,
    pub first_mismatch: Option<Mismatch>,
    /// The same comparison of the repeated baseline A2 against A1.
    pub baseline_compared: usize,
    pub baseline_matched: usize,
    pub baseline_first_mismatch: Option<Mismatch>,
}

#[derive(Serialize)]
pub struct Memory {
    pub status: MemoryStatus,
    /// The smaller baseline peak, so growth is never understated.
    pub baseline_peak_bytes: Option<u64>,
    pub candidate_peak_bytes: Option<u64>,
    pub delta_bytes: Option<i64>,
    pub budget_bytes: Option<u64>,
}

#[derive(Serialize)]
pub struct Report {
    pub version: u32,
    pub kind: &'static str,
    pub claim: &'static str,
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    pub metric: String,
    pub direction: Direction,
    pub cells: usize,
    pub a1: Side,
    pub b: Side,
    pub a2: Side,
    pub drift: Drift,
    pub effect: Effect,
    pub parity: Parity,
    pub memory: Memory,
    pub scope: &'static str,
}
impl Report {
    pub fn exit(&self) -> u8 {
        if self.verdict == Verdict::Promote {
            0
        } else {
            2
        }
    }
}

impl Receipt {
    fn admit(
        source: &'static str,
        sha256: String,
        metric: String,
        direction: Direction,
        peak_memory_bytes: Option<u64>,
        cells: impl ExactSizeIterator<Item = (String, f64, Option<String>)>,
    ) -> Result<Self> {
        if !(1..=MAX_CELLS).contains(&cells.len()) {
            return Err(format!("a receipt needs 1 to {MAX_CELLS} cells"));
        }
        if !name(&metric) {
            return Err("metric is not a plain name".into());
        }
        if peak_memory_bytes.is_some_and(|bytes| bytes > MAX_MEMORY_BYTES) {
            return Err("peak_memory_bytes exceeds 2^53".into());
        }
        let mut receipt = Self {
            source,
            sha256,
            metric,
            direction,
            ids: Vec::with_capacity(cells.len()),
            values: Vec::with_capacity(cells.len()),
            hashes: Vec::with_capacity(cells.len()),
            peak_memory_bytes,
        };
        let mut seen = std::collections::HashSet::with_capacity(cells.len());
        for (index, (id, value, hash)) in cells.enumerate() {
            if !name(&id) {
                return Err(format!("cell {index} id is not a plain name"));
            }
            if !VALUE_RANGE.contains(&value) {
                return Err(format!(
                    "cell {id} value must be positive, finite and within 1e-100 to 1e100"
                ));
            }
            if hash
                .as_deref()
                .is_some_and(|hash| !evidence::is_digest(hash))
            {
                return Err(format!(
                    "cell {id} output_sha256 is not 64 lowercase hex digits"
                ));
            }
            if !seen.insert(id.clone()) {
                return Err(format!("duplicate cell id {id}"));
            }
            receipt.ids.push(id);
            receipt.values.push(value);
            receipt.hashes.push(hash);
        }
        Ok(receipt)
    }
}

/// Names reach Markdown and terminals verbatim, so they carry no markup or control bytes.
fn name(text: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b))
}

fn load(path: &Path) -> Result<Receipt> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.is_dir() {
        let (sha256, medians) = crate::study::acquisition_medians(path)?;
        return Receipt::admit(
            "capture",
            sha256,
            CAPTURE_METRIC.into(),
            Direction::HigherIsBetter,
            None,
            medians.into_iter().map(|(id, value)| (id, value, None)),
        );
    }
    let bytes = evidence::read(path, FILE_CAP)?;
    let file: ReceiptFile =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid audit receipt: {e}"))?;
    if file.version != 1 || file.kind != RECEIPT_KIND {
        return Err(format!(
            "unsupported receipt; expected version 1 {RECEIPT_KIND}"
        ));
    }
    Receipt::admit(
        "audit-receipt",
        evidence::digest(&bytes),
        file.metric,
        file.direction,
        file.peak_memory_bytes,
        file.cells
            .into_iter()
            .map(|cell| (cell.id, cell.value, cell.output_sha256)),
    )
}

pub fn audit(options: &Options) -> Result<Report> {
    let (warn, fail) = (options.drift_warn_percent, options.drift_fail_percent);
    if !(warn.is_finite() && fail.is_finite() && 0.0 <= warn && warn <= fail) {
        return Err("drift thresholds must be finite with 0 <= warn <= fail".into());
    }
    let budget_bytes = options
        .max_mem_delta_gb
        .map(|gb| {
            let bytes = gb * 1e9;
            if (0.0..=MAX_MEMORY_BYTES as f64).contains(&bytes) {
                Ok(bytes.round() as u64)
            } else {
                Err("--max-mem-delta-gb must be a nonnegative decimal GB count")
            }
        })
        .transpose()?;
    let side = |role: &str, path: &Path| load(path).map_err(|e| format!("{role}: {e}"));
    let a1 = side("a1", &options.a1)?;
    let b = side("b", &options.b)?;
    let a2 = side("a2", &options.a2)?;
    for (role, other) in [("b", &b), ("a2", &a2)] {
        if other.metric != a1.metric || other.direction != a1.direction || other.ids != a1.ids {
            return Err(format!(
                "{role} does not carry a1's metric, direction and ordered cell ids"
            ));
        }
    }
    let effect = effect(&a1, &b, &a2);
    let drift = drift(&a1, &a2, effect.gain_percent, warn, fail);
    let parity = parity(&a1, &b, &a2);
    let memory = memory(&a1, &b, &a2, budget_bytes);
    let (verdict, reasons) = decide(&drift, &effect, &parity, &memory, options.require_parity);
    let report = |receipt: Receipt, path: &Path| Side {
        path: path.to_owned(),
        source: receipt.source,
        sha256: receipt.sha256,
        peak_memory_bytes: receipt.peak_memory_bytes,
        summary: Summary::of(&receipt.values),
    };
    Ok(Report {
        version: 1,
        kind: "aba2-promotion-audit-v1",
        claim: "declared-measurements-not-verified-execution",
        verdict,
        reasons,
        metric: a1.metric.clone(),
        direction: a1.direction,
        cells: a1.ids.len(),
        a1: report(a1, &options.a1),
        b: report(b, &options.b),
        a2: report(a2, &options.a2),
        drift,
        effect,
        parity,
        memory,
        scope: SCOPE,
    })
}

fn percent(after: f64, before: f64) -> f64 {
    (after - before) / before * 100.0
}

/// Linear interpolation between the two closest ranks of an ascending nonempty slice.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    let position = (sorted.len() - 1) as f64 * q;
    let lower = position.floor() as usize;
    let upper = (lower + 1).min(sorted.len() - 1);
    sorted[lower] + (sorted[upper] - sorted[lower]) * (position - lower as f64)
}

impl Summary {
    fn of(values: &[f64]) -> Self {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let cells = values.len() as f64;
        Self {
            mean: values.iter().sum::<f64>() / cells,
            median: quantile(&sorted, 0.5),
            p95: quantile(&sorted, 0.95),
            p99: quantile(&sorted, 0.99),
            geomean: (values.iter().map(|v| v.ln()).sum::<f64>() / cells).exp(),
        }
    }

    /// Each statistic's change from `before`, in percent of `before`.
    fn change_from(&self, before: &Self) -> Self {
        Self {
            mean: percent(self.mean, before.mean),
            median: percent(self.median, before.median),
            p95: percent(self.p95, before.p95),
            p99: percent(self.p99, before.p99),
            geomean: percent(self.geomean, before.geomean),
        }
    }
}

fn drift(a1: &Receipt, a2: &Receipt, gain_percent: f64, warn: f64, fail: f64) -> Drift {
    let change = Summary::of(&a2.values).change_from(&Summary::of(&a1.values));
    let gating = change.mean.abs().max(change.median.abs());
    let exceeds_half_gain = gating > gain_percent.abs() / 2.0;
    Drift {
        status: if gating > fail || exceeds_half_gain {
            DriftStatus::Fail
        } else if gating > warn {
            DriftStatus::Warn
        } else {
            DriftStatus::Ok
        },
        mean_percent: change.mean,
        median_percent: change.median,
        p95_percent: change.p95,
        gating_percent: gating,
        warn_percent: warn,
        fail_percent: fail,
        exceeds_half_gain,
    }
}

fn effect(a1: &Receipt, b: &Receipt, a2: &Receipt) -> Effect {
    let sign = match a1.direction {
        Direction::HigherIsBetter => 1.0,
        Direction::LowerIsBetter => -1.0,
    };
    let baseline: Vec<f64> = a1
        .values
        .iter()
        .zip(&a2.values)
        .map(|(first, second)| (first + second) / 2.0)
        .collect();
    let candidate = Summary::of(&b.values);
    let change_percent = candidate.change_from(&Summary::of(&baseline));
    let against = |side: &Receipt| sign * percent(candidate.mean, Summary::of(&side.values).mean);
    let (against_a1, against_a2) = (against(a1), against(a2));
    let mut gains: Vec<f64> = b
        .values
        .iter()
        .zip(&baseline)
        .map(|(after, before)| sign * percent(*after, *before))
        .collect();
    let cells_better = gains.iter().filter(|gain| **gain > 0.0).count();
    let cells_worse = gains.iter().filter(|gain| **gain < 0.0).count();
    let (signed_rank_p, signed_rank_method) = signed_rank(&gains);
    let interval = bootstrap(&b.values, &baseline, sign);
    let decisive = signed_rank_p <= ALPHA;
    let status = if decisive && interval[0] > 0.0 && against_a1 > 0.0 && against_a2 > 0.0 {
        EffectStatus::Gain
    } else if decisive && interval[1] < 0.0 && against_a1 < 0.0 && against_a2 < 0.0 {
        EffectStatus::Regression
    } else {
        EffectStatus::Inconclusive
    };
    let mean_cell_gain_percent = gains.iter().sum::<f64>() / gains.len() as f64;
    gains.sort_by(f64::total_cmp);
    Effect {
        status,
        change_percent,
        gain_percent: sign * change_percent.mean,
        gain_against_a1_percent: against_a1,
        gain_against_a2_percent: against_a2,
        gain_interval_percent: interval,
        confidence_level: CONFIDENCE,
        bootstrap_resamples: RESAMPLES,
        bootstrap_seed: SEED,
        mean_cell_gain_percent,
        median_cell_gain_percent: quantile(&gains, 0.5),
        cells_better,
        cells_worse,
        cells_tied: gains.len() - cells_better - cells_worse,
        sign_test_p: sign_test(cells_better, cells_worse),
        signed_rank_p,
        signed_rank_method,
        alpha: ALPHA,
    }
}

/// Percentile interval of the pooled gain when whole cells are resampled with replacement, so
/// each draw keeps a cell's candidate and baseline values together.
fn bootstrap(candidate: &[f64], baseline: &[f64], sign: f64) -> [f64; 2] {
    let cells = candidate.len();
    let mut state = SEED;
    let mut gains = Vec::with_capacity(RESAMPLES);
    for _ in 0..RESAMPLES {
        let (mut after, mut before) = (0.0, 0.0);
        for _ in 0..cells {
            // Multiply-shift maps a 64-bit draw onto 0..cells with bias below cells / 2^64.
            let draw = u128::from(crate::prose::next(&mut state));
            let cell = ((draw * cells as u128) >> 64) as usize;
            after += candidate[cell];
            before += baseline[cell];
        }
        gains.push(sign * percent(after, before));
    }
    gains.sort_by(f64::total_cmp);
    let tail = (1.0 - CONFIDENCE) / 2.0;
    [quantile(&gains, tail), quantile(&gains, 1.0 - tail)]
}

/// Exact two-sided binomial sign test over the cells that moved.
fn sign_test(better: usize, worse: usize) -> f64 {
    let moved = better + worse;
    if moved == 0 {
        return 1.0;
    }
    // Log space keeps the first terms representable for thousands of cells.
    let mut log_term = -(moved as f64) * std::f64::consts::LN_2;
    let mut tail = log_term.exp();
    for k in 1..=better.min(worse) {
        log_term += ((moved - k + 1) as f64 / k as f64).ln();
        tail += log_term.exp();
    }
    (2.0 * tail).min(1.0)
}

/// Two-sided Wilcoxon signed-rank p-value and its method. Unmoved cells are dropped and tied
/// magnitudes share their mean rank.
fn signed_rank(gains: &[f64]) -> (f64, &'static str) {
    let mut moved: Vec<f64> = gains.iter().copied().filter(|gain| *gain != 0.0).collect();
    moved.sort_by(|a, b| a.abs().total_cmp(&b.abs()));
    // Doubled ranks keep the mean rank of a tie group integral.
    let mut doubled = vec![0usize; moved.len()];
    let mut start = 0;
    while start < moved.len() {
        let mut end = start + 1;
        while end < moved.len() && moved[end].abs() == moved[start].abs() {
            end += 1;
        }
        doubled[start..end].fill(start + 1 + end);
        start = end;
    }
    let total: usize = doubled.iter().sum();
    let positive: usize = moved
        .iter()
        .zip(&doubled)
        .filter(|(gain, _)| **gain > 0.0)
        .map(|(_, rank)| rank)
        .sum();
    // The null distribution is symmetric about total / 2, so the smaller tail is doubled.
    let lower = positive.min(total - positive);
    if moved.len() > EXACT_RANK_CELLS {
        (normal_rank_tail(&doubled, lower), "normal-approximation")
    } else {
        (exact_rank_tail(&doubled, lower), "exact")
    }
}

/// Two-sided probability that the doubled positive-rank sum lies at least as far from its null
/// mean as `lower`, from the exact distribution: each rank joins with probability one half.
fn exact_rank_tail(doubled: &[usize], lower: usize) -> f64 {
    let mut mass = vec![0.0; doubled.iter().sum::<usize>() + 1];
    mass[0] = 1.0;
    let mut reach = 0;
    for &rank in doubled {
        for sum in (0..=reach).rev() {
            let half = mass[sum] / 2.0;
            mass[sum] = half;
            mass[sum + rank] += half;
        }
        reach += rank;
    }
    (2.0 * mass[..=lower].iter().sum::<f64>()).min(1.0)
}

/// The same tail from a normal distribution with the tie-corrected variance.
fn normal_rank_tail(doubled: &[usize], lower: usize) -> f64 {
    let mean = doubled.iter().sum::<usize>() as f64 / 2.0;
    let variance = doubled.iter().map(|rank| (rank * rank) as f64).sum::<f64>() / 4.0;
    // One doubled unit is the usual half-rank continuity correction.
    let z = (mean - lower as f64 - 1.0).max(0.0) / variance.sqrt();
    erfc(z / std::f64::consts::SQRT_2).min(1.0)
}

/// Complementary error function for nonnegative input: the Numerical Recipes Chebyshev fit,
/// with relative error below 1.2e-7.
fn erfc(x: f64) -> f64 {
    const FIT: [f64; 10] = [
        -1.26551223,
        1.00002368,
        0.37409196,
        0.09678418,
        -0.18628806,
        0.27886807,
        -1.13520398,
        1.48851587,
        -0.82215223,
        0.17087277,
    ];
    let t = 1.0 / (1.0 + 0.5 * x);
    t * (FIT.iter().rev().fold(0.0, |sum, c| sum * t + c) - x * x).exp()
}

/// Cells hashed on both sides, how many agree, and the first that does not.
fn hashes(a1: &Receipt, other: &Receipt) -> (usize, usize, Option<Mismatch>) {
    let (mut compared, mut matched, mut first) = (0, 0, None);
    for (index, pair) in a1.hashes.iter().zip(&other.hashes).enumerate() {
        let (Some(expected), Some(observed)) = pair else {
            continue;
        };
        compared += 1;
        if expected == observed {
            matched += 1;
        } else if first.is_none() {
            first = Some(Mismatch {
                index,
                cell: a1.ids[index].clone(),
                a1_sha256: expected.clone(),
                other_sha256: observed.clone(),
            });
        }
    }
    (compared, matched, first)
}

fn parity(a1: &Receipt, b: &Receipt, a2: &Receipt) -> Parity {
    let total = a1.ids.len();
    let (compared, matched, first_mismatch) = hashes(a1, b);
    let (baseline_compared, baseline_matched, baseline_first_mismatch) = hashes(a1, a2);
    Parity {
        status: if matched < compared {
            ParityStatus::ParityFail
        } else if baseline_matched < baseline_compared {
            ParityStatus::BaselineParityFail
        } else if compared == total && baseline_compared == total {
            ParityStatus::ParityPass
        } else if compared == 0 && baseline_compared == 0 {
            ParityStatus::ParityUnavailable
        } else {
            ParityStatus::ParityPartial
        },
        total,
        compared,
        matched,
        first_mismatch,
        baseline_compared,
        baseline_matched,
        baseline_first_mismatch,
    }
}

fn memory(a1: &Receipt, b: &Receipt, a2: &Receipt, budget_bytes: Option<u64>) -> Memory {
    let baseline = [a1.peak_memory_bytes, a2.peak_memory_bytes]
        .into_iter()
        .flatten()
        .min();
    // Admission bounds both peaks by 2^53, so the difference fits.
    let delta = baseline
        .zip(b.peak_memory_bytes)
        .map(|(before, after)| after as i64 - before as i64);
    Memory {
        status: match (delta, budget_bytes) {
            (None, _) => MemoryStatus::Unavailable,
            (Some(_), None) => MemoryStatus::NotGated,
            (Some(delta), Some(budget)) if delta > budget as i64 => MemoryStatus::Fail,
            (Some(_), Some(_)) => MemoryStatus::Pass,
        },
        baseline_peak_bytes: baseline,
        candidate_peak_bytes: b.peak_memory_bytes,
        delta_bytes: delta,
        budget_bytes,
    }
}

/// Decimal units only: 1 GB is 10^9 bytes and 1 MB is 10^6 bytes.
fn decimal_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.1} MB", bytes as f64 / 1e6)
    }
}

fn signed_size(delta: i64) -> String {
    let sign = if delta < 0 { '-' } else { '+' };
    format!("{sign}{}", decimal_size(delta.unsigned_abs()))
}

fn p_value(p: f64) -> String {
    if p < 0.0001 {
        "<0.0001".into()
    } else {
        format!("{p:.4}")
    }
}

fn effect_text(effect: &Effect) -> String {
    format!(
        "gain {:+.2}% (95% interval {:+.2}% to {:+.2}%), signed-rank p {} ({}), {:+.2}% against A1 and {:+.2}% against A2",
        effect.gain_percent,
        effect.gain_interval_percent[0],
        effect.gain_interval_percent[1],
        p_value(effect.signed_rank_p),
        effect.signed_rank_method,
        effect.gain_against_a1_percent,
        effect.gain_against_a2_percent
    )
}

fn drift_text(drift: &Drift) -> String {
    let rule = if drift.gating_percent > drift.fail_percent {
        format!("exceeds the {:.2}% failure threshold", drift.fail_percent)
    } else if drift.exceeds_half_gain {
        "exceeds half the measured gain".into()
    } else {
        format!("exceeds the {:.2}% warning threshold", drift.warn_percent)
    };
    format!("baseline drift {:.2}% {rule}", drift.gating_percent)
}

/// Correctness outranks memory, memory outranks an invalid run, and only a valid run can turn
/// its measured effect into promotion or a speed rejection.
fn decide(
    drift: &Drift,
    effect: &Effect,
    parity: &Parity,
    memory: &Memory,
    require_parity: bool,
) -> (Verdict, Vec<String>) {
    let mut reasons = Vec::new();
    let mut hold = false;
    let cell = |mismatch: &Option<Mismatch>| {
        mismatch.as_ref().map_or_else(String::new, |m| {
            format!("; first at cell {} ({})", m.index, m.cell)
        })
    };
    match parity.status {
        ParityStatus::ParityFail => reasons.push(format!(
            "PARITY_FAIL: B output differs from A1 in {} of {} hashed cells{}",
            parity.compared - parity.matched,
            parity.compared,
            cell(&parity.first_mismatch)
        )),
        ParityStatus::BaselineParityFail => {
            hold = true;
            reasons.push(format!(
                "BASELINE_PARITY_FAIL: A2 does not reproduce A1 output in {} of {} hashed cells{}",
                parity.baseline_compared - parity.baseline_matched,
                parity.baseline_compared,
                cell(&parity.baseline_first_mismatch)
            ));
        }
        ParityStatus::ParityPartial => {
            hold = true;
            reasons.push(format!(
                "PARITY_PARTIAL: incomplete hash coverage (A1/B {}/{}; A1/A2 {}/{})",
                parity.compared, parity.total, parity.baseline_compared, parity.total
            ));
        }
        ParityStatus::ParityUnavailable if require_parity => {
            hold = true;
            reasons.push(
                "PARITY_UNAVAILABLE: --require-parity needs output hashes on A1, B and A2".into(),
            );
        }
        ParityStatus::ParityUnavailable | ParityStatus::ParityPass => (),
    }
    match (memory.status, memory.delta_bytes, memory.budget_bytes) {
        (MemoryStatus::Fail, Some(delta), Some(budget)) => reasons.push(format!(
            "MEM_FAIL: peak memory changed {}, over the {} budget",
            signed_size(delta),
            decimal_size(budget)
        )),
        (MemoryStatus::Unavailable, _, Some(_)) => {
            hold = true;
            reasons.push(
                "MEM_UNAVAILABLE: --max-mem-delta-gb needs peak memory on B and a baseline".into(),
            );
        }
        _ => (),
    }
    match drift.status {
        DriftStatus::Fail => {
            hold = true;
            reasons.push(format!("DRIFT_FAIL: {}", drift_text(drift)));
        }
        DriftStatus::Warn => reasons.push(format!("DRIFT_WARN: {}", drift_text(drift))),
        DriftStatus::Ok => (),
    }
    reasons.push(match effect.status {
        EffectStatus::Gain => format!("GAIN: {}", effect_text(effect)),
        EffectStatus::Regression => format!("REGRESSION: {}", effect_text(effect)),
        EffectStatus::Inconclusive => format!("INCONCLUSIVE: {}", effect_text(effect)),
    });
    if effect.cells_better + effect.cells_worse < MIN_DECISIVE_CELLS {
        reasons.push(format!(
            "UNDERPOWERED: {} moved cells cannot reach p <= {ALPHA}; at least {MIN_DECISIVE_CELLS} are needed",
            effect.cells_better + effect.cells_worse
        ));
    }
    let verdict = if parity.status == ParityStatus::ParityFail {
        Verdict::RejectParity
    } else if memory.status == MemoryStatus::Fail {
        Verdict::RejectRegression
    } else if hold {
        Verdict::HoldNoisy
    } else {
        match effect.status {
            EffectStatus::Gain => Verdict::Promote,
            EffectStatus::Regression => Verdict::RejectRegression,
            EffectStatus::Inconclusive => Verdict::HoldNoisy,
        }
    };
    (verdict, reasons)
}

fn label<T: Serialize>(status: &T) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// A compact table that pastes into a pull request or an item unchanged.
pub fn markdown(report: &Report) -> String {
    let (effect, drift, parity, memory) = (
        &report.effect,
        &report.drift,
        &report.parity,
        &report.memory,
    );
    let change = &effect.change_percent;
    let size = |bytes: Option<u64>| bytes.map(decimal_size);
    let mut text = format!(
        "## A/B/A2 audit: {}\n\n| Check | Status | Detail |\n|---|---|---|\n",
        label(&report.verdict)
    );
    text.push_str(&format!(
        "| Effect | {} | gain {:+.2}%, 95% interval {:+.2}% to {:+.2}% |\n",
        label(&effect.status),
        effect.gain_percent,
        effect.gain_interval_percent[0],
        effect.gain_interval_percent[1]
    ));
    text.push_str(&format!(
        "| Change | {} | mean {:+.2}%, median {:+.2}%, p95 {:+.2}%, p99 {:+.2}%, geomean {:+.2}% |\n",
        match report.direction {
            Direction::HigherIsBetter => "higher is better",
            Direction::LowerIsBetter => "lower is better",
        },
        change.mean,
        change.median,
        change.p95,
        change.p99,
        change.geomean
    ));
    text.push_str(&format!(
        "| Tests | p {} | signed-rank ({}); sign test p {}; {} better, {} worse, {} tied |\n",
        p_value(effect.signed_rank_p),
        effect.signed_rank_method,
        p_value(effect.sign_test_p),
        effect.cells_better,
        effect.cells_worse,
        effect.cells_tied
    ));
    text.push_str(&format!(
        "| Drift | {} | A2 against A1: mean {:+.2}%, median {:+.2}%, p95 {:+.2}%; warn {:.2}%, fail {:.2}% |\n",
        label(&drift.status),
        drift.mean_percent,
        drift.median_percent,
        drift.p95_percent,
        drift.warn_percent,
        drift.fail_percent
    ));
    text.push_str(&format!(
        "| Parity | {} | {} / {} matched, {} hashed; A2 against A1 {} / {} |\n",
        label(&parity.status),
        parity.matched,
        parity.total,
        parity.compared,
        parity.baseline_matched,
        parity.baseline_compared
    ));
    text.push_str(&format!(
        "| Memory | {} | change {}; A {}, B {}; budget {} |\n",
        label(&memory.status),
        OrNull(memory.delta_bytes.map(signed_size)),
        OrNull(size(memory.baseline_peak_bytes)),
        OrNull(size(memory.candidate_peak_bytes)),
        OrNull(size(memory.budget_bytes))
    ));
    text.push_str(&format!(
        "| Cells | {} | {} |\n\n",
        report.cells, report.metric
    ));
    for reason in &report.reasons {
        text.push_str(&format!("- {reason}\n"));
    }
    text.push_str(&format!("\n{}\n", report.scope));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= 1e-12 * expected.abs().max(1.0),
            "{actual} != {expected}"
        );
    }

    #[test]
    fn quantiles_interpolate_between_closest_ranks() {
        let values = [10.0, 20.0, 30.0, 40.0, 50.0];
        close(quantile(&values, 0.5), 30.0);
        close(quantile(&values, 0.95), 48.0);
        close(quantile(&values, 0.0), 10.0);
        close(quantile(&values, 1.0), 50.0);
        close(quantile(&[1.0, 2.0], 0.5), 1.5);
        close(quantile(&[7.0], 0.99), 7.0);
    }

    #[test]
    fn sign_test_matches_exact_binomial_tails() {
        close(sign_test(0, 0), 1.0);
        close(sign_test(8, 0), 2.0 / 256.0);
        close(sign_test(0, 8), 2.0 / 256.0);
        // P(X <= 2) for Binomial(10, 1/2) is 56 / 1024.
        close(sign_test(8, 2), 112.0 / 1024.0);
        close(sign_test(5, 5), 1.0);
    }

    #[test]
    fn signed_rank_is_exact_for_small_samples_and_ties() {
        assert_eq!(signed_rank(&[0.0, 0.0]), (1.0, "exact"));
        // All of 1..=6 positive: only the two extreme sign patterns of 64 are as far out.
        let (p, method) = signed_rank(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        close(p, 2.0 / 64.0);
        assert_eq!(method, "exact");
        // W+ = 13 of 15 over ranks 1..=5; sums of at most 2 arise in 3 of 32 patterns.
        close(signed_rank(&[-2.0, 1.0, 3.0, 4.0, 5.0]).0, 6.0 / 32.0);
        // Magnitudes tie at mean rank 1.5 and 3.5; W+ = 8.5 of 10, and only the patterns with a
        // negative sum of at most 1.5 (none, or one 1.5) are as far out: 3 of 16.
        close(signed_rank(&[1.0, -1.0, 2.0, 2.0]).0, 6.0 / 16.0);
        // Direction does not matter for a two-sided test.
        close(
            signed_rank(&[-1.0, -2.0, -3.0, -4.0, -5.0, -6.0]).0,
            2.0 / 64.0,
        );
    }

    #[test]
    fn normal_approximation_tracks_the_exact_rank_distribution() {
        // Untied ranks at the exact limit, with tails from ordinary to rare.
        let doubled: Vec<usize> = (1..=EXACT_RANK_CELLS).map(|rank| 2 * rank).collect();
        let mean = doubled.iter().sum::<usize>() / 2;
        for lower in [mean, mean * 9 / 10, mean * 17 / 20, mean * 4 / 5] {
            let exact = exact_rank_tail(&doubled, lower);
            let approximate = normal_rank_tail(&doubled, lower);
            assert!(
                (exact.ln() - approximate.ln()).abs() < 0.05,
                "{lower}: {exact} {approximate}"
            );
        }
        // Far out the approximation errs toward the larger, more cautious p-value.
        let far = mean * 7 / 10;
        assert!(normal_rank_tail(&doubled, far) >= exact_rank_tail(&doubled, far));
        let (_, method) = signed_rank(&vec![1.0; EXACT_RANK_CELLS + 1]);
        assert_eq!(method, "normal-approximation");
        assert!((erfc(0.0) - 1.0).abs() < 1.2e-7);
        assert!((erfc(1.0) - 0.157_299_207).abs() < 1e-7);
        assert!((erfc(2.5) - 4.069_520e-4).abs() < 1e-9);
    }

    #[test]
    fn bootstrap_is_fixed_and_degenerate_without_variation() {
        let baseline = [100.0, 101.0, 99.0, 100.5, 99.5, 100.0, 102.0, 98.0];
        let candidate = baseline.map(|value| value * 1.05);
        let [low, high] = bootstrap(&candidate, &baseline, 1.0);
        close(low, 5.0);
        close(high, 5.0);
        let noisy = [104.0, 107.5, 103.0, 106.0, 104.5, 105.0, 108.0, 102.0];
        let first = bootstrap(&noisy, &baseline, 1.0);
        assert_eq!(first, bootstrap(&noisy, &baseline, 1.0));
        assert!(first[0] < first[1] && first[0] > 0.0);
        let flipped = bootstrap(&noisy, &baseline, -1.0);
        close(flipped[0], -first[1]);
        close(flipped[1], -first[0]);
    }

    #[test]
    fn sizes_use_decimal_units_only() {
        assert_eq!(decimal_size(0), "0.0 MB");
        assert_eq!(decimal_size(512_000_000), "512.0 MB");
        assert_eq!(decimal_size(1_000_000_000), "1.00 GB");
        // 1 GiB is 1.07 decimal GB.
        assert_eq!(decimal_size(1 << 30), "1.07 GB");
        assert_eq!(signed_size(-250_000_000), "-250.0 MB");
        assert_eq!(signed_size(1_500_000_000), "+1.50 GB");
    }

    fn test_receipt(count: usize, value: f64, hashes: Vec<Option<String>>) -> Receipt {
        Receipt::admit(
            "audit-receipt",
            "0".repeat(64),
            "tokens_per_second".into(),
            Direction::HigherIsBetter,
            None,
            (0..count)
                .zip(hashes)
                .map(|(index, hash)| (format!("prompt-{index:03}"), value, hash)),
        )
        .unwrap()
    }

    fn test_hashes(count: usize, present: usize) -> Vec<Option<String>> {
        (0..count)
            .map(|index| (index < present).then(|| format!("{index:064x}")))
            .collect()
    }

    #[test]
    fn parity_gate_requires_all_three_arms_and_fails_closed_on_missing_hashes() {
        let n = 12;
        let full = test_hashes(n, n);
        let empty = test_hashes(n, 0);
        let half = test_hashes(n, 6);
        let check = |a1_h: &[Option<String>], b_h: &[Option<String>], a2_h: &[Option<String>]| {
            let a1 = test_receipt(n, 100.0, a1_h.to_vec());
            let b = test_receipt(n, 105.0, b_h.to_vec());
            let a2 = test_receipt(n, 100.0, a2_h.to_vec());
            let eff = effect(&a1, &b, &a2);
            let dr = drift(&a1, &a2, eff.gain_percent, 1.5, 3.0);
            let mem = memory(&a1, &b, &a2, None);
            let par = parity(&a1, &b, &a2);
            let (opt_verdict, _) = decide(&dr, &eff, &par, &mem, false);
            let (req_verdict, req_reasons) = decide(&dr, &eff, &par, &mem, true);
            (par, opt_verdict, req_verdict, req_reasons)
        };

        let (par, opt, req, _) = check(&full, &full, &full);
        assert_eq!(par.status, ParityStatus::ParityPass);
        assert_eq!((par.total, par.compared, par.matched), (n, n, n));
        assert_eq!((par.baseline_compared, par.baseline_matched), (n, n));
        assert_eq!((opt, req), (Verdict::Promote, Verdict::Promote));

        for a2_present in [0, 1, 6, 11] {
            let a2_h = test_hashes(n, a2_present);
            let (par, opt, req, reasons) = check(&full, &full, &a2_h);
            assert_eq!(par.status, ParityStatus::ParityPartial);
            assert_eq!((par.compared, par.matched), (n, n));
            assert_eq!(
                (par.baseline_compared, par.baseline_matched),
                (a2_present, a2_present)
            );
            assert_eq!((opt, req), (Verdict::HoldNoisy, Verdict::HoldNoisy));
            assert!(
                reasons
                    .iter()
                    .any(|r| r.contains(&format!("A1/B {n}/{n}; A1/A2 {a2_present}/{n}")))
            );
        }

        for b_present in [0, 11] {
            let b_h = test_hashes(n, b_present);
            let (par, opt, req, _) = check(&full, &b_h, &full);
            assert_eq!(par.status, ParityStatus::ParityPartial);
            assert_eq!((par.compared, par.matched), (b_present, b_present));
            assert_eq!((par.baseline_compared, par.baseline_matched), (n, n));
            assert_eq!((opt, req), (Verdict::HoldNoisy, Verdict::HoldNoisy));
        }

        let (par, opt, req, reasons) = check(&empty, &full, &full);
        assert_eq!(par.status, ParityStatus::ParityUnavailable);
        assert_eq!((par.compared, par.baseline_compared), (0, 0));
        assert_eq!((opt, req), (Verdict::Promote, Verdict::HoldNoisy));
        assert!(reasons.iter().any(|r| r.contains("A1, B and A2")));

        let (par, opt, req, _) = check(&half, &full, &full);
        assert_eq!(par.status, ParityStatus::ParityPartial);
        assert_eq!((par.compared, par.baseline_compared), (6, 6));
        assert_eq!((opt, req), (Verdict::HoldNoisy, Verdict::HoldNoisy));

        let (par, opt, req, _) = check(&empty, &empty, &empty);
        assert_eq!(par.status, ParityStatus::ParityUnavailable);
        assert_eq!((opt, req), (Verdict::Promote, Verdict::HoldNoisy));

        let mut bad_b = full.clone();
        bad_b[3] = Some("b".repeat(64));
        let mut bad_a2 = full.clone();
        bad_a2[7] = Some("c".repeat(64));
        let (par, opt, req, _) = check(&full, &bad_b, &bad_a2);
        assert_eq!(par.status, ParityStatus::ParityFail);
        assert_eq!(par.first_mismatch.as_ref().map(|m| m.index), Some(3));
        assert_eq!(
            par.baseline_first_mismatch.as_ref().map(|m| m.index),
            Some(7)
        );
        assert_eq!((opt, req), (Verdict::RejectParity, Verdict::RejectParity));

        let (par, opt, req, _) = check(&full, &empty, &bad_a2);
        assert_eq!(par.status, ParityStatus::BaselineParityFail);
        assert_eq!(par.compared, 0);
        assert_eq!((par.baseline_compared, par.baseline_matched), (n, n - 1));
        assert_eq!((opt, req), (Verdict::HoldNoisy, Verdict::HoldNoisy));
    }
}
