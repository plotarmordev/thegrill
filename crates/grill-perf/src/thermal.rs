//! Deterministic thermal and power guard decisions for offline trace replay
//! and live run collection.
//!
//! Arithmetic is integer thousandths on monotonic timestamps, so one trace and
//! one set of limits always produce one receipt.
mod live;

pub use live::{
    GuardArgs, GuardConfig, LiveMonitor, PreflightConfig, PreflightOutcome, RunReceipt,
    STOPPED_STATUS, format_run_summary,
};

use crate::{
    evidence,
    model::{OrNull, Result},
};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, fmt, path::Path, path::PathBuf, str::FromStr};

/// Exit status when the guard blocks or trips; distinct from 1 (error) and 2 (incomplete).
pub const EXIT: u8 = 4;
const TRACE_CAP: usize = 4 * 1024 * 1024;
const SAMPLE_CAP: usize = 100_000;
const SCOPE: &str = "offline replay of an operator-supplied trace; no sensor was read and no live run was guarded; sampled values are not peaks between samples";
const NO_CLTM_COVERAGE: &str = "--thermal-on-gpu-cap stop requires GPU_CLTM counter coverage. Supply a baseline on the cool preflight sample and at least one measured interval.";
const COOL_FIRST: &str = "No request would be dispatched. Let every node fall to the pre-flight maximum, reduce concurrent GPU load on stacked or neighbouring nodes or improve their airflow, then retry; raise --thermal-cooldown-timeout-s only if a longer wait is acceptable.";
const STOP_AND_COOL: &str = "In-flight requests would be cancelled and no further wave started. Let every node fall to the pre-flight maximum, reduce concurrent GPU load on stacked or neighbouring nodes or improve their airflow, then start a new capture in a fresh directory; evidence retained before the trip stays valid.";

/// Thousandths of a unit (C, W, s or C/s); JSON and text carry the decimal value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Milli(pub i64);

impl FromStr for Milli {
    type Err = String;
    fn from_str(text: &str) -> Result<Self> {
        let (negative, body) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (whole, fraction) = body.split_once('.').unwrap_or((body, "0"));
        if whole.is_empty()
            || whole.len() > 9
            || fraction.is_empty()
            || fraction.len() > 3
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err("expected a decimal number with at most three fraction digits".into());
        }
        let mut value = whole.parse::<i64>().map_err(|e| e.to_string())? * 1000;
        for (digit, scale) in fraction.bytes().zip([100, 10, 1]) {
            value += i64::from(digit - b'0') * scale;
        }
        Ok(Self(if negative { -value } else { value }))
    }
}

impl fmt::Display for Milli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let (whole, fraction) = (self.0.unsigned_abs() / 1000, self.0.unsigned_abs() % 1000);
        if fraction == 0 {
            write!(f, "{sign}{whole}")
        } else {
            let digits = format!("{fraction:03}");
            write!(f, "{sign}{whole}.{}", digits.trim_end_matches('0'))
        }
    }
}

impl Serialize for Milli {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0 as f64 / 1000.0)
    }
}

impl<'de> Deserialize<'de> for Milli {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        if !value.is_finite() || value.abs() > 1e9 {
            return Err(serde::de::Error::custom("number outside the decimal range"));
        }
        Ok(Self((value * 1000.0).round() as i64))
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuCapPolicy {
    #[default]
    Record,
    Stop,
}

impl GpuCapPolicy {
    fn is_record(&self) -> bool {
        *self == Self::Record
    }
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Record new Apple GPU capped time and continue, or stop on the first capped interval.
    #[arg(long, value_enum, default_value = "record")]
    #[serde(default, skip_serializing_if = "GpuCapPolicy::is_record")]
    pub thermal_on_gpu_cap: GpuCapPolicy,
    /// Hottest temperature in C at which collection may start.
    #[arg(long, default_value = "78", value_name = "C")]
    pub thermal_preflight_max_c: Milli,
    /// Longest cooldown wait in seconds before failing fast; 0 never waits.
    #[arg(long, default_value = "300", value_name = "S")]
    pub thermal_cooldown_timeout_s: Milli,
    /// Temperature in C at or above which the breaker trips.
    #[arg(long, default_value = "82", value_name = "C")]
    pub thermal_abort_c: Milli,
    /// Optional power in W at or above which the breaker trips.
    #[arg(long, value_name = "W")]
    pub power_abort_w: Option<Milli>,
    /// Rise in C/s across the ramp window at or above which the breaker trips.
    #[arg(long, default_value = "0.25", value_name = "C_PER_S")]
    pub thermal_ramp_abort_c_per_s: Milli,
    /// Sliding window in seconds over which the ramp rate is measured.
    #[arg(long, default_value = "10", value_name = "S")]
    pub thermal_ramp_window_s: Milli,
    /// Temperature in C from which the ramp rule applies; a cold start warming up is not a runaway.
    #[arg(long, default_value = "78", value_name = "C")]
    pub thermal_ramp_arm_c: Milli,
}

impl Limits {
    pub(super) fn validate(&self) -> Result<()> {
        if self.thermal_preflight_max_c >= self.thermal_abort_c
            || self.thermal_cooldown_timeout_s.0 < 0
            || self.thermal_ramp_abort_c_per_s.0 <= 0
            || self.thermal_ramp_window_s.0 <= 0
            || self.power_abort_w.is_some_and(|power| power.0 <= 0)
        {
            return Err("thermal limits need a pre-flight maximum below the abort ceiling, a nonnegative cooldown timeout and positive ramp rate, ramp window and power ceiling".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trace {
    version: u32,
    samples: Vec<Sample>,
}

/// Cumulative IOReport GPU_CLTM residency. Keep ticks exact even below the
/// displayed percentage's precision; the timebase cancels in the ratio.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CltmCounters {
    pub capped_ticks: u64,
    pub uncapped_ticks: u64,
}

impl CltmCounters {
    fn observation(self, window_s: Option<Milli>) -> String {
        format!(
            "{} capped / {} uncapped GPU_CLTM ticks over {} s",
            self.capped_ticks,
            self.uncapped_ticks,
            OrNull(window_s)
        )
    }

    fn delta(self, previous: Self) -> Result<Self> {
        let capped_ticks = self.capped_ticks.checked_sub(previous.capped_ticks);
        let uncapped_ticks = self.uncapped_ticks.checked_sub(previous.uncapped_ticks);
        match (capped_ticks, uncapped_ticks) {
            (Some(0), Some(0)) => Err("GPU_CLTM residency counters did not advance".into()),
            (Some(capped_ticks), Some(uncapped_ticks)) => Ok(Self {
                capped_ticks,
                uncapped_ticks,
            }),
            _ => Err("GPU_CLTM residency counter decreased".into()),
        }
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// First observed capped interval and number of affected polls for this sensor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GpuCapSummary {
    pub first_at_s: Milli,
    pub first_window_s: Milli,
    pub first_delta: CltmCounters,
    pub capped_intervals: u64,
}

impl fmt::Display for GpuCapSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GPU_CLTM capped intervals: {}; first observed at {} s ({}).",
            self.capped_intervals,
            self.first_at_s,
            self.first_delta.observation(Some(self.first_window_s))
        )
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub t_ms: u64,
    pub temperature_c: Milli,
    #[serde(default)]
    pub power_w: Option<Milli>,
    #[serde(default)]
    pub gpu_cltm: Option<CltmCounters>,
}

#[derive(Clone, Copy)]
enum Reason {
    PreflightCooldownTimeout,
    TemperatureCeiling,
    PowerCeiling,
    AppleGpuCltm,
    RampRate,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::PreflightCooldownTimeout => "preflight_cooldown_timeout",
            Self::TemperatureCeiling => "temperature_ceiling",
            Self::PowerCeiling => "power_ceiling",
            Self::AppleGpuCltm => "apple_gpu_cltm",
            Self::RampRate => "ramp_rate",
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Trip {
    pub reason: &'static str,
    pub at_s: Milli,
    pub observed: Milli,
    pub limit: Milli,
    pub unit: &'static str,
    pub window_s: Option<Milli>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_cltm_delta: Option<CltmCounters>,
    pub recovery: &'static str,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Preflight {
    pub outcome: &'static str,
    pub polls: u64,
    pub waited_s: Milli,
    pub start_c: Milli,
    pub end_c: Milli,
}

#[derive(Debug, Serialize)]
pub struct Receipt {
    pub version: u32,
    pub kind: &'static str,
    pub scope: &'static str,
    pub config: Limits,
    pub preflight: Preflight,
    pub samples: u64,
    pub min_c: Option<Milli>,
    pub max_c: Option<Milli>,
    pub avg_c: Option<Milli>,
    pub max_ramp_c_per_s: Option<Milli>,
    pub max_power_w: Option<Milli>,
    #[serde(skip_serializing_if = "is_zero")]
    pub gpu_cltm_intervals: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_cltm_cap: Option<GpuCapSummary>,
    pub tripped: bool,
    pub trip_reason: Option<&'static str>,
    pub trip: Option<Trip>,
}

/// Rounds to the nearest integer, halves away from zero; `denominator` is positive.
pub(super) fn nearest(numerator: i128, denominator: i128) -> Milli {
    Milli(((2 * numerator + numerator.signum() * denominator) / (2 * denominator)) as i64)
}

fn trip(
    reason: Reason,
    sample: &Sample,
    observed: Milli,
    limit: Milli,
    unit: &'static str,
) -> Trip {
    Trip {
        reason: reason.name(),
        at_s: Milli(sample.t_ms as i64),
        observed,
        limit,
        unit,
        window_s: None,
        gpu_cltm_delta: None,
        recovery: match reason {
            Reason::PreflightCooldownTimeout => COOL_FIRST,
            _ => STOP_AND_COOL,
        },
    }
}

pub(super) struct Breaker<'a> {
    limits: &'a Limits,
    pub(super) samples: u64,
    pub(super) gpu_cltm_intervals: u64,
    gpu_cltm_cap: Option<GpuCapSummary>,
    // A live node may have finished its last preflight poll before the run clock starts.
    previous_cltm: Option<(i64, CltmCounters)>,
    pub(super) sum: i128,
    pub(super) min: i64,
    pub(super) max: i64,
    pub(super) max_power: Option<i64>,
    /// Steepest full-window rise as (milli-C, milliseconds).
    pub(super) max_ramp: Option<(i64, u64)>,
    /// The newest raw temperatures, at most three, oldest first.
    raw: VecDeque<i64>,
    /// Median-of-three temperatures still inside the ramp window, oldest first.
    filtered: VecDeque<(u64, i64)>,
}

impl<'a> Breaker<'a> {
    pub(super) fn new(limits: &'a Limits, previous_cltm: Option<(i64, CltmCounters)>) -> Self {
        Self {
            limits,
            samples: 0,
            gpu_cltm_intervals: 0,
            gpu_cltm_cap: None,
            previous_cltm,
            sum: 0,
            min: i64::MAX,
            max: i64::MIN,
            max_power: None,
            max_ramp: None,
            raw: VecDeque::new(),
            filtered: VecDeque::new(),
        }
    }

    pub(super) fn observe(&mut self, sample: &Sample) -> Result<Option<Trip>> {
        let cap = self.observe_cltm(sample)?;
        let threshold = self.observe_thresholds(sample);
        Ok(cap.or(threshold))
    }

    fn observe_cltm(&mut self, sample: &Sample) -> Result<Option<Trip>> {
        let Some(current) = sample.gpu_cltm else {
            return if self.previous_cltm.is_some() {
                Err("GPU_CLTM counters missing after a counter baseline".into())
            } else {
                Ok(None)
            };
        };
        let current_ms = sample.t_ms as i64;
        let Some((previous_ms, previous)) = self.previous_cltm.replace((current_ms, current))
        else {
            return Ok(None);
        };
        let delta = current.delta(previous)?;
        self.gpu_cltm_intervals += 1;
        if delta.capped_ticks == 0 {
            return Ok(None);
        }
        let window_s = Milli(current_ms - previous_ms);
        let cap = self.gpu_cltm_cap.get_or_insert(GpuCapSummary {
            first_at_s: Milli(current_ms),
            first_window_s: window_s,
            first_delta: delta,
            capped_intervals: 0,
        });
        cap.capped_intervals += 1;
        if self.limits.thermal_on_gpu_cap == GpuCapPolicy::Record {
            return Ok(None);
        }
        let capped = i128::from(delta.capped_ticks);
        let percent = nearest(capped * 100_000, capped + i128::from(delta.uncapped_ticks));
        let mut result = trip(Reason::AppleGpuCltm, sample, percent, Milli(0), "%");
        result.window_s = Some(window_s);
        result.gpu_cltm_delta = Some(delta);
        Ok(Some(result))
    }

    /// Hard ceilings act on the raw sample; only the ramp rule is filtered.
    fn observe_thresholds(&mut self, sample: &Sample) -> Option<Trip> {
        let limits = self.limits;
        let temperature = sample.temperature_c.0;
        self.samples += 1;
        self.sum += i128::from(temperature);
        self.min = self.min.min(temperature);
        self.max = self.max.max(temperature);
        if let Some(power) = sample.power_w {
            self.max_power = Some(self.max_power.map_or(power.0, |max| max.max(power.0)));
        }
        let ramp = self.ramp(sample.t_ms, temperature);
        if sample.temperature_c >= limits.thermal_abort_c {
            return Some(trip(
                Reason::TemperatureCeiling,
                sample,
                sample.temperature_c,
                limits.thermal_abort_c,
                "c",
            ));
        }
        if let (Some(power), Some(limit)) = (sample.power_w, limits.power_abort_w)
            && power >= limit
        {
            return Some(trip(Reason::PowerCeiling, sample, power, limit, "w"));
        }
        let (delta, span, filtered) = ramp?;
        if filtered < limits.thermal_ramp_arm_c.0
            || i128::from(delta) * 1000
                < i128::from(limits.thermal_ramp_abort_c_per_s.0) * i128::from(span)
        {
            return None;
        }
        let observed = nearest(i128::from(delta) * 1000, i128::from(span));
        let mut tripped = trip(
            Reason::RampRate,
            sample,
            observed,
            limits.thermal_ramp_abort_c_per_s,
            "c_per_s",
        );
        tripped.window_s = Some(Milli(span as i64));
        Some(tripped)
    }

    /// The rise from the newest filtered sample at least one window old, once one exists.
    /// A median of three removes any single-sample glitch before a rate is formed.
    fn ramp(&mut self, t_ms: u64, temperature: i64) -> Option<(i64, u64, i64)> {
        if self.raw.len() == 3 {
            self.raw.pop_front();
        }
        self.raw.push_back(temperature);
        if self.raw.len() < 3 {
            return None;
        }
        let (low, high) = (self.raw[0].min(self.raw[1]), self.raw[0].max(self.raw[1]));
        let filtered = self.raw[2].clamp(low, high);
        let window = self.limits.thermal_ramp_window_s.0 as u64;
        self.filtered.push_back((t_ms, filtered));
        while self.filtered.len() > 1 && self.filtered[1].0 + window <= t_ms {
            self.filtered.pop_front();
        }
        let (reference_ms, reference) = self.filtered[0];
        if reference_ms + window > t_ms {
            return None;
        }
        let (delta, span) = (filtered - reference, t_ms - reference_ms);
        if self.max_ramp.is_none_or(|(rise, over)| {
            i128::from(delta) * i128::from(over) > i128::from(rise) * i128::from(span)
        }) {
            self.max_ramp = Some((delta, span));
        }
        Some((delta, span, filtered))
    }
}

/// Leading samples are pre-flight polls until one is cool enough; the rest are in flight.
pub fn replay(limits: &Limits, samples: &[Sample]) -> Result<Receipt> {
    limits.validate()?;
    let first = samples.first().ok_or("thermal trace has no samples")?;
    let mut preflight = None;
    let mut tripped = None;
    for (index, sample) in samples.iter().enumerate() {
        let waited = Milli((sample.t_ms - first.t_ms) as i64);
        let record = |outcome| Preflight {
            outcome,
            polls: index as u64 + 1,
            waited_s: waited,
            start_c: first.temperature_c,
            end_c: sample.temperature_c,
        };
        if sample.temperature_c <= limits.thermal_preflight_max_c {
            if limits.thermal_on_gpu_cap == GpuCapPolicy::Stop && sample.gpu_cltm.is_none() {
                return Err(NO_CLTM_COVERAGE.into());
            }
            preflight = Some((
                record(if index == 0 { "cool" } else { "cooled" }),
                index + 1,
            ));
            break;
        }
        if waited >= limits.thermal_cooldown_timeout_s {
            tripped = Some(trip(
                Reason::PreflightCooldownTimeout,
                sample,
                sample.temperature_c,
                limits.thermal_preflight_max_c,
                "c",
            ));
            preflight = Some((record("blocked"), samples.len()));
            break;
        }
    }
    let (preflight, in_flight) = preflight.ok_or(
        "thermal trace ends during the pre-flight cooldown, before the gate opens or times out",
    )?;
    let baseline = &samples[in_flight - 1];
    let mut breaker = Breaker::new(limits, baseline.gpu_cltm.map(|c| (baseline.t_ms as i64, c)));
    for sample in &samples[in_flight..] {
        tripped = breaker.observe(sample)?;
        if tripped.is_some() {
            break;
        }
    }
    if tripped.is_none()
        && limits.thermal_on_gpu_cap == GpuCapPolicy::Stop
        && breaker.gpu_cltm_intervals == 0
    {
        return Err(NO_CLTM_COVERAGE.into());
    }
    let observed = breaker.samples > 0;
    Ok(Receipt {
        version: 1,
        kind: "thermal-guard-replay-v1",
        scope: SCOPE,
        config: limits.clone(),
        preflight,
        samples: breaker.samples,
        min_c: observed.then_some(Milli(breaker.min)),
        max_c: observed.then_some(Milli(breaker.max)),
        avg_c: observed.then(|| nearest(breaker.sum, i128::from(breaker.samples))),
        max_ramp_c_per_s: breaker
            .max_ramp
            .map(|(delta, span)| nearest(i128::from(delta) * 1000, i128::from(span))),
        max_power_w: breaker.max_power.map(Milli),
        gpu_cltm_intervals: breaker.gpu_cltm_intervals,
        gpu_cltm_cap: breaker.gpu_cltm_cap,
        tripped: tripped.is_some(),
        trip_reason: tripped.as_ref().map(|trip| trip.reason),
        trip: tripped,
    })
}

fn load(path: &Path) -> Result<Vec<Sample>> {
    let trace: Trace = serde_json::from_slice(&evidence::read(path, TRACE_CAP)?)
        .map_err(|e| format!("invalid thermal trace: {e}"))?;
    if trace.version != 1
        || trace.samples.is_empty()
        || trace.samples.len() > SAMPLE_CAP
        || trace
            .samples
            .windows(2)
            .any(|pair| pair[1].t_ms <= pair[0].t_ms)
        || trace.samples.iter().any(|sample| {
            sample.t_ms > 86_400_000_000
                || !(-50_000..=150_000).contains(&sample.temperature_c.0)
                || sample
                    .power_w
                    .is_some_and(|power| !(0..=100_000_000).contains(&power.0))
        })
    {
        return Err("thermal trace needs version 1 and 1..=100000 samples with strictly increasing t_ms, temperature_c within -50..=150 and power_w within 0..=100000".into());
    }
    Ok(trace.samples)
}

fn human(receipt: &Receipt) -> String {
    let mut text = match &receipt.trip {
        Some(Trip {
            gpu_cltm_delta: Some(delta),
            at_s,
            window_s,
            recovery,
            ..
        }) => format!(
            "TRIPPED: apple_gpu_cltm at {at_s} s: {}\nRecovery: {recovery}\n",
            delta.observation(*window_s)
        ),
        Some(trip) => format!(
            "TRIPPED: {} at {} s: observed {} {unit}, limit {} {unit}\nRecovery: {}\n",
            trip.reason,
            trip.at_s,
            trip.observed,
            trip.limit,
            trip.recovery,
            unit = trip.unit
        ),
        None => "NOT TRIPPED: every sample stayed inside the declared limits\n".to_owned(),
    };
    text.push_str(&format!(
        "Pre-flight: {}; {} polls; waited {} s; {} C at the first poll, {} C at the last\n",
        receipt.preflight.outcome,
        receipt.preflight.polls,
        receipt.preflight.waited_s,
        receipt.preflight.start_c,
        receipt.preflight.end_c
    ));
    text.push_str(&format!(
        "In-flight: {} samples; temperature min {} C, avg {} C, max {} C; max ramp {} C/s; max power {} W\n",
        receipt.samples,
        OrNull(receipt.min_c),
        OrNull(receipt.avg_c),
        OrNull(receipt.max_c),
        OrNull(receipt.max_ramp_c_per_s),
        OrNull(receipt.max_power_w)
    ));
    if let Some(cap) = receipt.gpu_cltm_cap {
        text.push_str(&format!("{cap}\n"));
    }
    text.push_str(&format!("Scope: {}\n", receipt.scope));
    text
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Replay a recorded temperature and power trace through the pre-flight gate and circuit breaker.
    Replay {
        trace: PathBuf,
        #[command(flatten)]
        limits: Limits,
        #[arg(long)]
        json: bool,
    },
}

pub fn execute(command: Command) -> Result<u8> {
    let Command::Replay {
        trace,
        limits,
        json,
    } = command;
    let receipt = replay(&limits, &load(&trace)?)?;
    if json {
        crate::print_json(&receipt)?;
    } else {
        print!("{}", human(&receipt));
    }
    Ok(if receipt.tripped { EXIT } else { 0 })
}

#[cfg(test)]
#[path = "../tests/support/thermal.rs"]
mod tests;
