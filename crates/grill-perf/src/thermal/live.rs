//! Live sensor backends, pre-flight cooldown gate and background in-flight
//! monitoring for `run`, `baseline`, `check` and `capacity run`.
use super::{
    Breaker, CltmCounters, GpuCapPolicy, GpuCapSummary, Limits, Milli, NO_CLTM_COVERAGE, Sample,
    Trip, is_zero, nearest,
};
use crate::{
    model::{OrNull, Result},
    process,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::Path,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::watch;

/// Session terminal status when the live thermal guard blocks or aborts collection.
pub const STOPPED_STATUS: &str = "stopped-by-thermal-guard";

const LIVE_SCOPE: &str = "live sensor polling during collection; sampled values are not peaks between samples and do not replace hardware firmware protection";
const LIVE_COOL_FIRST: &str = "No request was dispatched. Let every node fall to the pre-flight maximum, reduce concurrent GPU load on stacked or neighbouring nodes or improve their airflow, then retry; raise --thermal-cooldown-timeout-s only if a longer wait is acceptable.";
const LIVE_STOP_AND_COOL: &str = "In-flight requests were cancelled and no further wave was started. Let every node fall to the pre-flight maximum, reduce concurrent GPU load on stacked or neighbouring nodes or improve their airflow, then start a new capture in a fresh directory; evidence retained before the trip stays valid.";
const SENSOR_ERROR_RECOVERY: &str = "Check that the thermal sensor binary or command is reachable, exits 0 within --thermal-sensor-timeout-s, and returns a supported thermal reading; pass --thermal-on-sensor-error fail-open only if running without thermal protection is acceptable.";

const DEFAULT_PREFLIGHT_MAX_C: i64 = 78_000;
const DEFAULT_COOLDOWN_TIMEOUT_MS: i64 = 300_000;
const DEFAULT_ABORT_C: i64 = 82_000;
const DEFAULT_RAMP_ABORT_C_PER_S: i64 = 250;
const DEFAULT_RAMP_WINDOW_MS: i64 = 10_000;
const DEFAULT_RAMP_ARM_C: i64 = 78_000;
const DEFAULT_POLL_INTERVAL_MS: i64 = 1_000;
const DEFAULT_SENSOR_TIMEOUT_MS: i64 = 5_000;
const MIN_INTERVAL_MS: i64 = 50;
const MAX_INTERVAL_MS: i64 = 60_000;
const MAX_SENSORS: usize = 16;
const SENSOR_CMD_CAP: usize = 4096;
const SENSOR_LABEL_CAP: usize = 64;
const SENSOR_STDOUT_CAP: usize = 64 * 1024;
const SENSOR_STDERR_CAP: usize = 16 * 1024;
const SLEEP_SLICE: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SensorErrorPolicy {
    /// Block or abort collection when a sensor probe fails, times out or emits invalid output.
    #[default]
    FailClosed,
    /// Record sensor errors and continue collection without tripping on probe failure.
    FailOpen,
}

#[derive(clap::Args, Clone, Debug, Default)]
pub struct GuardArgs {
    /// When a sensor reports new Apple GPU capped time, record it and continue (default), or stop.
    #[arg(long, value_enum)]
    pub thermal_on_gpu_cap: Option<GpuCapPolicy>,
    /// Enable live pre-flight cooldown gate and in-flight thermal/power breaker.
    #[arg(long)]
    pub thermal_guard: bool,
    /// Custom sensor command to poll (repeatable; optional `LABEL=COMMAND` prefix for multi-node setups).
    /// Accepts temperature/power CSV or one JSON GPU_CLTM snapshot; defaults to local nvidia-smi.
    #[arg(long, value_name = "CMD")]
    pub thermal_sensor_cmd: Vec<String>,
    /// Sensor polling interval in seconds (default 1).
    #[arg(long, value_name = "S")]
    pub thermal_poll_interval_s: Option<Milli>,
    /// Hard per-poll timeout for each sensor command in seconds (default 5).
    #[arg(long, value_name = "S")]
    pub thermal_sensor_timeout_s: Option<Milli>,
    /// Policy when a sensor probe fails, times out or emits invalid output (default fail-closed).
    #[arg(long, value_enum)]
    pub thermal_on_sensor_error: Option<SensorErrorPolicy>,
    /// Hottest temperature in C at which collection may start (default 78).
    #[arg(long, value_name = "C")]
    pub thermal_preflight_max_c: Option<Milli>,
    /// Longest cooldown wait in seconds before failing fast; 0 never waits (default 300).
    #[arg(long, value_name = "S")]
    pub thermal_cooldown_timeout_s: Option<Milli>,
    /// Temperature in C at or above which the breaker trips (default 82).
    #[arg(long, value_name = "C")]
    pub thermal_abort_c: Option<Milli>,
    /// Optional power in W at or above which the breaker trips (default off).
    #[arg(long, value_name = "W")]
    pub power_abort_w: Option<Milli>,
    /// Rise in C/s across the ramp window at or above which the breaker trips (default 0.25).
    #[arg(long, value_name = "C_PER_S")]
    pub thermal_ramp_abort_c_per_s: Option<Milli>,
    /// Sliding window in seconds over which the ramp rate is measured (default 10).
    #[arg(long, value_name = "S")]
    pub thermal_ramp_window_s: Option<Milli>,
    /// Temperature in C from which the ramp rule applies (default 78).
    #[arg(long, value_name = "C")]
    pub thermal_ramp_arm_c: Option<Milli>,
}

impl GuardArgs {
    pub fn enabled(&self) -> bool {
        self.thermal_guard
            || self.thermal_on_gpu_cap.is_some()
            || !self.thermal_sensor_cmd.is_empty()
            || self.thermal_poll_interval_s.is_some()
            || self.thermal_sensor_timeout_s.is_some()
            || self.thermal_on_sensor_error.is_some()
            || self.thermal_preflight_max_c.is_some()
            || self.thermal_cooldown_timeout_s.is_some()
            || self.thermal_abort_c.is_some()
            || self.power_abort_w.is_some()
            || self.thermal_ramp_abort_c_per_s.is_some()
            || self.thermal_ramp_window_s.is_some()
            || self.thermal_ramp_arm_c.is_some()
    }

    pub fn resolve(&self) -> Result<Option<GuardConfig>> {
        if !self.enabled() {
            return Ok(None);
        }
        let limits = Limits {
            thermal_on_gpu_cap: self.thermal_on_gpu_cap.unwrap_or_default(),
            thermal_preflight_max_c: self
                .thermal_preflight_max_c
                .unwrap_or(Milli(DEFAULT_PREFLIGHT_MAX_C)),
            thermal_cooldown_timeout_s: self
                .thermal_cooldown_timeout_s
                .unwrap_or(Milli(DEFAULT_COOLDOWN_TIMEOUT_MS)),
            thermal_abort_c: self.thermal_abort_c.unwrap_or(Milli(DEFAULT_ABORT_C)),
            power_abort_w: self.power_abort_w,
            thermal_ramp_abort_c_per_s: self
                .thermal_ramp_abort_c_per_s
                .unwrap_or(Milli(DEFAULT_RAMP_ABORT_C_PER_S)),
            thermal_ramp_window_s: self
                .thermal_ramp_window_s
                .unwrap_or(Milli(DEFAULT_RAMP_WINDOW_MS)),
            thermal_ramp_arm_c: self.thermal_ramp_arm_c.unwrap_or(Milli(DEFAULT_RAMP_ARM_C)),
        };
        limits.validate()?;
        let poll_interval_s = self
            .thermal_poll_interval_s
            .unwrap_or(Milli(DEFAULT_POLL_INTERVAL_MS));
        let sensor_timeout_s = self
            .thermal_sensor_timeout_s
            .unwrap_or(Milli(DEFAULT_SENSOR_TIMEOUT_MS));
        if !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&poll_interval_s.0)
            || !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&sensor_timeout_s.0)
        {
            return Err(
                "thermal poll interval and sensor timeout must be within 0.05..=60 s".into(),
            );
        }
        let sensors = parse_sensor_specs(&self.thermal_sensor_cmd)?;
        Ok(Some(GuardConfig {
            limits,
            poll_interval_s,
            sensor_timeout_s,
            on_sensor_error: self.thermal_on_sensor_error.unwrap_or_default(),
            sensors,
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SensorSpec {
    NvidiaSmi { label: String },
    Command { label: String, command: String },
}

impl SensorSpec {
    fn label(&self) -> &str {
        match self {
            Self::NvidiaSmi { label } | Self::Command { label, .. } => label,
        }
    }

    fn build(&self) -> Box<dyn Sensor> {
        match self {
            Self::NvidiaSmi { label } => Box::new(NvidiaSmiSensor {
                label: label.clone(),
            }),
            Self::Command { label, command } => Box::new(ShellSensor {
                label: label.clone(),
                command: command.clone(),
            }),
        }
    }
}

#[derive(Clone, Debug)]
pub struct GuardConfig {
    pub limits: Limits,
    pub poll_interval_s: Milli,
    pub sensor_timeout_s: Milli,
    pub on_sensor_error: SensorErrorPolicy,
    pub(crate) sensors: Vec<SensorSpec>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PreflightConfig {
    pub nodes: Vec<String>,
    pub on_sensor_error: SensorErrorPolicy,
    pub poll_interval_s: Milli,
    pub sensor_timeout_s: Milli,
    pub limits: Limits,
}

impl GuardConfig {
    fn coverage_trip(&self, has_coverage: bool, at_s: Milli) -> Option<LiveTrip> {
        (self.limits.thermal_on_gpu_cap == GpuCapPolicy::Stop && !has_coverage).then(|| LiveTrip {
            node: self
                .sensors
                .iter()
                .map(SensorSpec::label)
                .collect::<Vec<_>>()
                .join(", "),
            reason: "gpu_cltm_unobserved".into(),
            at_s,
            observed: None,
            limit: None,
            unit: None,
            window_s: None,
            detail: Some(NO_CLTM_COVERAGE.into()),
            gpu_cltm_delta: None,
            recovery: "Check the probe on the serving Mac and allow time for two readings.".into(),
        })
    }

    pub fn preflight_view(&self) -> PreflightConfig {
        PreflightConfig {
            nodes: self
                .sensors
                .iter()
                .map(|sensor| sensor.label().to_owned())
                .collect(),
            on_sensor_error: self.on_sensor_error,
            poll_interval_s: self.poll_interval_s,
            sensor_timeout_s: self.sensor_timeout_s,
            limits: self.limits.clone(),
        }
    }

    pub fn start(
        &self,
        parent_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
        deadline: Option<Instant>,
    ) -> PreflightOutcome {
        let sensors = self.sensors.iter().map(SensorSpec::build).collect();
        start_with_sensors(self.clone(), sensors, parent_cancelled, deadline)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reading {
    pub temperature_c: Milli,
    pub power_w: Option<Milli>,
    pub gpu_cltm: Result<Option<CltmCounters>, &'static str>,
}

pub(crate) trait Sensor: Send {
    fn label(&self) -> &str;
    fn read(&mut self, timeout: Duration, cancelled: &(dyn Fn() -> bool + Sync))
    -> Result<Reading>;
}

struct NvidiaSmiSensor {
    label: String,
}

impl Sensor for NvidiaSmiSensor {
    fn label(&self) -> &str {
        &self.label
    }

    fn read(
        &mut self,
        timeout: Duration,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Reading> {
        let argv = [
            OsString::from("--query-gpu=temperature.gpu,power.draw"),
            OsString::from("--format=csv,noheader,nounits"),
        ];
        let output = process::run_with_cancel(
            &process::Request {
                program: Path::new("nvidia-smi"),
                argv: &argv,
                env: &[],
                cwd: None,
                deadline: timeout,
                stdout_cap: SENSOR_STDOUT_CAP,
                stderr_cap: SENSOR_STDERR_CAP,
                truncation_fatal: false,
            },
            cancelled,
        );
        interpret_probe(&self.label, timeout, &output)
    }
}

struct ShellSensor {
    label: String,
    command: String,
}

impl Sensor for ShellSensor {
    fn label(&self) -> &str {
        &self.label
    }

    fn read(
        &mut self,
        timeout: Duration,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Reading> {
        let argv = [OsString::from("-c"), OsString::from(&self.command)];
        let output = process::run_with_cancel(
            &process::Request {
                program: Path::new("/bin/sh"),
                argv: &argv,
                env: &[],
                cwd: None,
                deadline: timeout,
                stdout_cap: SENSOR_STDOUT_CAP,
                stderr_cap: SENSOR_STDERR_CAP,
                truncation_fatal: false,
            },
            cancelled,
        );
        interpret_probe(&self.label, timeout, &output)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LivePreflight {
    pub outcome: String,
    pub polls: u64,
    pub waited_s: Milli,
    pub start_c: Option<Milli>,
    pub end_c: Option<Milli>,
}

impl LivePreflight {
    fn new(
        outcome: &str,
        polls: u64,
        waited_ms: u64,
        start_c: Option<Milli>,
        end_c: Option<Milli>,
    ) -> Self {
        Self {
            outcome: outcome.into(),
            polls,
            waited_s: Milli(waited_ms as i64),
            start_c,
            end_c,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveTrip {
    pub node: String,
    pub reason: String,
    pub at_s: Milli,
    pub observed: Option<Milli>,
    pub limit: Option<Milli>,
    pub unit: Option<String>,
    pub window_s: Option<Milli>,
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_cltm_delta: Option<CltmCounters>,
    pub recovery: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_cltm_cap: Option<GpuCapSummary>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub gpu_cltm_intervals: u64,
    pub label: String,
    pub samples: u64,
    pub sensor_errors: u64,
    pub min_c: Option<Milli>,
    pub max_c: Option<Milli>,
    pub avg_c: Option<Milli>,
    pub max_ramp_c_per_s: Option<Milli>,
    pub max_power_w: Option<Milli>,
    pub last_sensor_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunReceipt {
    pub version: u32,
    pub kind: String,
    pub scope: String,
    pub on_sensor_error: SensorErrorPolicy,
    pub poll_interval_s: Milli,
    pub sensor_timeout_s: Milli,
    pub config: Limits,
    pub preflight: LivePreflight,
    pub samples: u64,
    pub sensor_errors: u64,
    pub last_sensor_error: Option<String>,
    pub min_c: Option<Milli>,
    pub max_c: Option<Milli>,
    pub avg_c: Option<Milli>,
    pub max_ramp_c_per_s: Option<Milli>,
    pub max_power_w: Option<Milli>,
    pub tripped: bool,
    pub trip_reason: Option<String>,
    pub trip: Option<LiveTrip>,
    pub nodes: Vec<NodeSummary>,
}

pub enum PreflightOutcome {
    Ready(LiveMonitor),
    Blocked(RunReceipt),
    Interrupted(RunReceipt),
    Deadline(RunReceipt),
}

struct NodeOutcome {
    gpu_cltm_cap: Option<GpuCapSummary>,
    gpu_cltm_intervals: u64,
    label: String,
    samples: u64,
    sum: i128,
    min: i64,
    max: i64,
    max_power: Option<i64>,
    max_ramp: Option<(i64, u64)>,
    sensor_errors: u64,
    last_sensor_error: Option<String>,
}

impl NodeOutcome {
    fn summary(&self) -> NodeSummary {
        let observed = self.samples > 0;
        NodeSummary {
            gpu_cltm_cap: self.gpu_cltm_cap,
            gpu_cltm_intervals: self.gpu_cltm_intervals,
            label: self.label.clone(),
            samples: self.samples,
            sensor_errors: self.sensor_errors,
            min_c: observed.then_some(Milli(self.min)),
            max_c: observed.then_some(Milli(self.max)),
            avg_c: observed.then(|| nearest(self.sum, i128::from(self.samples))),
            max_ramp_c_per_s: self
                .max_ramp
                .map(|(delta, span)| nearest(i128::from(delta) * 1000, i128::from(span))),
            max_power_w: self.max_power.map(Milli),
            last_sensor_error: self.last_sensor_error.clone(),
        }
    }
}

pub struct LiveMonitor {
    origin: Instant,
    config: GuardConfig,
    preflight: LivePreflight,
    stop_flag: Arc<AtomicBool>,
    stop_state: Arc<(Mutex<bool>, Condvar)>,
    tripped_flag: Arc<AtomicBool>,
    first_trip: Arc<Mutex<Option<LiveTrip>>>,
    trip_rx: watch::Receiver<bool>,
    handles: Vec<(String, JoinHandle<NodeOutcome>)>,
}

impl LiveMonitor {
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.trip_rx.clone()
    }

    pub fn tripped(&self) -> bool {
        self.tripped_flag.load(Ordering::Acquire)
    }

    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let (lock, condvar) = &*self.stop_state;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        condvar.notify_all();
    }

    pub fn finish(mut self, completed: bool) -> RunReceipt {
        self.signal_stop();
        let outcomes = self.join_all();
        let trip = self
            .first_trip
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let trip = trip.or_else(|| {
            if !completed {
                return None;
            }
            self.config.coverage_trip(
                outcomes.iter().any(|node| node.gpu_cltm_intervals > 0),
                Milli(self.origin.elapsed().as_millis() as i64),
            )
        });
        build_receipt(&self.config, self.preflight.clone(), outcomes, trip)
    }

    fn join_all(&mut self) -> Vec<NodeOutcome> {
        self.handles
            .drain(..)
            .map(|(label, handle)| match handle.join() {
                Ok(outcome) => outcome,
                Err(_) => NodeOutcome {
                    gpu_cltm_cap: None,
                    gpu_cltm_intervals: 0,
                    label,
                    samples: 0,
                    sum: 0,
                    min: i64::MAX,
                    max: i64::MIN,
                    max_power: None,
                    max_ramp: None,
                    sensor_errors: 1,
                    last_sensor_error: Some("sensor monitor thread terminated unexpectedly".into()),
                },
            })
            .collect()
    }
}

impl Drop for LiveMonitor {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            self.signal_stop();
            let _ = self.join_all();
        }
    }
}

fn parse_sensor_specs(specs: &[String]) -> Result<Vec<SensorSpec>> {
    if specs.is_empty() {
        return Ok(vec![SensorSpec::NvidiaSmi {
            label: "local".into(),
        }]);
    }
    if specs.len() > MAX_SENSORS {
        return Err(format!(
            "at most {MAX_SENSORS} thermal sensors are supported"
        ));
    }
    let mut labels = BTreeSet::new();
    let mut parsed = Vec::with_capacity(specs.len());
    for (index, raw) in specs.iter().enumerate() {
        if raw.trim().is_empty() || raw.len() > SENSOR_CMD_CAP || raw.chars().any(char::is_control)
        {
            return Err(
                "thermal sensor command must be nonempty, control-free text within 4096 bytes"
                    .into(),
            );
        }
        let (label, command) = split_sensor_label(raw, index)?;
        if !labels.insert(label.clone()) {
            return Err(format!("duplicate thermal sensor label {label}"));
        }
        parsed.push(SensorSpec::Command { label, command });
    }
    Ok(parsed)
}

fn valid_label(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= SENSOR_LABEL_CAP
        && text.as_bytes()[0].is_ascii_alphanumeric()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn split_sensor_label(raw: &str, index: usize) -> Result<(String, String)> {
    if let Some((prefix, rest)) = raw.split_once('=')
        && valid_label(prefix)
    {
        let command = rest.trim();
        if command.is_empty() {
            return Err(format!("thermal sensor {prefix} has an empty command"));
        }
        return Ok((prefix.to_owned(), command.to_owned()));
    }
    Ok((format!("sensor-{index}"), raw.trim().to_owned()))
}

fn sanitize_snippet(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    let mut out = String::new();
    for ch in trimmed.chars() {
        if ch.is_control() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
        if out.len() >= 180 {
            out.push_str("...");
            break;
        }
    }
    out.trim().to_owned()
}

fn interpret_probe(label: &str, timeout: Duration, output: &process::Output) -> Result<Reading> {
    if output.cancelled {
        return Err(format!("sensor {label} probe cancelled"));
    }
    if output.timed_out {
        return Err(format!(
            "sensor {label} timed out after {} ms",
            timeout.as_millis()
        ));
    }
    if !output.spawned {
        return Err(format!(
            "sensor {label} failed to start: {}",
            output.failure.as_deref().unwrap_or("spawn failed")
        ));
    }
    if !output.status.is_some_and(|status| status.success()) {
        let code = output
            .status
            .and_then(|status| status.code())
            .map_or_else(|| "signal".to_owned(), |code| code.to_string());
        let stderr = sanitize_snippet(&output.stderr);
        return Err(if stderr.is_empty() {
            format!("sensor {label} exited with status {code}")
        } else {
            format!("sensor {label} exited with status {code}: {stderr}")
        });
    }
    parse_sensor_reading(&output.stdout).map_err(|error| format!("sensor {label}: {error}"))
}

fn parse_decimal_milli(text: &str) -> Result<Milli> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty numeric field".into());
    }
    let body = trimmed.strip_prefix('-').unwrap_or(trimmed);
    let (whole, fraction) = match body.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (body, None),
    };
    if whole.is_empty()
        || whole.len() > 9
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction
            .is_some_and(|f| f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!(
            "invalid decimal value '{}'",
            sanitize_snippet(trimmed.as_bytes())
        ));
    }
    let value: f64 = trimmed.parse().map_err(|_| "decimal value outside range")?;
    if !value.is_finite() || value.abs() > 1e9 {
        return Err("decimal value outside range".into());
    }
    Ok(Milli((value * 1000.0).round() as i64))
}

fn is_missing_power(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("n/a")
        || trimmed.eq_ignore_ascii_case("[n/a]")
        || trimmed.eq_ignore_ascii_case("not supported")
        || trimmed.eq_ignore_ascii_case("[not supported]")
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed == "-"
}

pub(crate) fn parse_sensor_reading(bytes: &[u8]) -> Result<Reading> {
    let text = std::str::from_utf8(bytes).map_err(|_| "sensor output is not valid UTF-8")?;
    if text.trim_start().starts_with('{') {
        // JSON is one snapshot from one named sensor. Combining cumulative
        // counters from different devices would make their deltas meaningless.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum CounterField {
            Valid(CltmCounters),
            Invalid(serde::de::IgnoredAny),
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Snapshot {
            temperature_c: Milli,
            power_w: Option<Milli>,
            gpu_cltm: Option<CounterField>,
        }
        let snapshot: Snapshot = serde_json::from_str(text)
            .map_err(|error| format!("invalid GPU_CLTM snapshot: {error}"))?;
        if !(-50_000..=150_000).contains(&snapshot.temperature_c.0)
            || snapshot
                .power_w
                .is_some_and(|p| !(0..=100_000_000).contains(&p.0))
        {
            return Err("GPU_CLTM snapshot temperature or power outside sensor range".into());
        }
        return Ok(Reading {
            temperature_c: snapshot.temperature_c,
            power_w: snapshot.power_w,
            gpu_cltm: match snapshot.gpu_cltm {
                Some(CounterField::Valid(counters)) => Ok(Some(counters)),
                Some(CounterField::Invalid(_)) => Err("invalid GPU_CLTM counters"),
                None => Err("missing GPU_CLTM counters"),
            },
        });
    }
    let mut max_temp: Option<Milli> = None;
    let mut max_power: Option<Milli> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(',');
        let temp_field = fields.next().unwrap_or("");
        let power_field = fields.next();
        if fields.next().is_some() {
            return Err("expected `temperature[, power]` CSV fields".into());
        }
        let temp = parse_decimal_milli(temp_field)?;
        if !(-50_000..=150_000).contains(&temp.0) {
            return Err("sensor temperature outside -50..=150 C".into());
        }
        let power = match power_field {
            Some(field) if !is_missing_power(field) => {
                let value = parse_decimal_milli(field)?;
                if !(0..=100_000_000).contains(&value.0) {
                    return Err("sensor power outside 0..=100000 W".into());
                }
                Some(value)
            }
            _ => None,
        };
        max_temp = Some(max_temp.map_or(temp, |current| current.max(temp)));
        if let Some(power) = power {
            max_power = Some(max_power.map_or(power, |current| current.max(power)));
        }
    }
    let temperature_c = max_temp.ok_or("sensor produced no temperature readings")?;
    Ok(Reading {
        temperature_c,
        power_w: max_power,
        gpu_cltm: Ok(None),
    })
}

fn effective_timeout(base: Duration, deadline: Option<Instant>) -> Duration {
    match deadline {
        Some(deadline) => base.min(
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        ),
        None => base,
    }
}

fn poll_all_once(
    sensors: &mut [Box<dyn Sensor>],
    timeout: Duration,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Vec<Result<(Reading, Instant)>> {
    let poll = |sensor: &mut Box<dyn Sensor>| {
        sensor
            .read(timeout, cancelled)
            .map(|reading| (reading, Instant::now()))
    };
    if sensors.len() == 1 {
        return vec![poll(&mut sensors[0])];
    }
    thread::scope(|scope| {
        let handles: Vec<_> = sensors
            .iter_mut()
            .map(|sensor| scope.spawn(move || poll(sensor)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("sensor poll thread panicked".into()))
            })
            .collect()
    })
}

fn sleep_until_interruptible(
    until: Instant,
    parent_cancelled: &dyn Fn() -> bool,
    deadline: Option<Instant>,
) {
    let target = deadline.map_or(until, |deadline| until.min(deadline));
    while Instant::now() < target {
        if parent_cancelled() {
            break;
        }
        let remaining = target.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(SLEEP_SLICE));
    }
}

#[derive(Clone, Default)]
struct SensorPreflight {
    errors: u64,
    last_error: Option<String>,
    cltm: Option<(Instant, CltmCounters)>,
}

impl SensorPreflight {
    fn observe(
        &mut self,
        label: &str,
        poll: Result<(Reading, Instant)>,
        hottest: &mut Option<(String, Milli)>,
    ) -> Option<String> {
        let baseline = poll.and_then(|(reading, finished)| {
            if hottest
                .as_ref()
                .is_none_or(|(_, max)| reading.temperature_c > *max)
            {
                *hottest = Some((label.to_owned(), reading.temperature_c));
            }
            reading
                .gpu_cltm
                .map(|counters| counters.map(|c| (finished, c)))
                .map_err(str::to_owned)
        });
        match baseline {
            Ok(counters) => {
                self.cltm = counters;
                None
            }
            Err(error) => {
                self.cltm = None;
                self.errors += 1;
                self.last_error = Some(error.clone());
                Some(error)
            }
        }
    }
}

fn preflight_nodes(sensors: &[Box<dyn Sensor>], history: &[SensorPreflight]) -> Vec<NodeOutcome> {
    sensors
        .iter()
        .zip(history)
        .map(|(sensor, node)| NodeOutcome {
            gpu_cltm_cap: None,
            gpu_cltm_intervals: 0,
            label: sensor.label().to_owned(),
            samples: 0,
            sum: 0,
            min: i64::MAX,
            max: i64::MIN,
            max_power: None,
            max_ramp: None,
            sensor_errors: node.errors,
            last_sensor_error: node.last_error.clone(),
        })
        .collect()
}

fn preflight_receipt(
    config: &GuardConfig,
    sensors: &[Box<dyn Sensor>],
    history: &[SensorPreflight],
    preflight: LivePreflight,
    trip: Option<LiveTrip>,
) -> RunReceipt {
    build_receipt(config, preflight, preflight_nodes(sensors, history), trip)
}

pub(crate) fn start_with_sensors(
    config: GuardConfig,
    mut sensors: Vec<Box<dyn Sensor>>,
    parent_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    deadline: Option<Instant>,
) -> PreflightOutcome {
    let preflight_start = Instant::now();
    let poll_interval = Duration::from_millis(config.poll_interval_s.0 as u64);
    let base_timeout = Duration::from_millis(config.sensor_timeout_s.0 as u64);
    let cooldown_ms = config.limits.thermal_cooldown_timeout_s.0 as u64;
    let cooldown_deadline = preflight_start + Duration::from_millis(cooldown_ms);
    let mut history = vec![SensorPreflight::default(); sensors.len()];
    let mut polls = 0u64;
    let mut start_c: Option<Milli> = None;
    let mut end_c: Option<Milli> = None;

    let outcome_name = loop {
        let elapsed = || preflight_start.elapsed().as_millis().min(i64::MAX as u128) as u64;
        if parent_cancelled() {
            return PreflightOutcome::Interrupted(preflight_receipt(
                &config,
                &sensors,
                &history,
                LivePreflight::new("interrupted", polls, elapsed(), start_c, end_c),
                None,
            ));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return PreflightOutcome::Deadline(preflight_receipt(
                &config,
                &sensors,
                &history,
                LivePreflight::new("budget_exhausted", polls, elapsed(), start_c, end_c),
                None,
            ));
        }
        let poll_cancel =
            || parent_cancelled() || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        let readings = poll_all_once(
            &mut sensors,
            effective_timeout(base_timeout, deadline),
            &poll_cancel,
        );
        let waited_ms = elapsed();
        if parent_cancelled() {
            return PreflightOutcome::Interrupted(preflight_receipt(
                &config,
                &sensors,
                &history,
                LivePreflight::new("interrupted", polls, waited_ms, start_c, end_c),
                None,
            ));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return PreflightOutcome::Deadline(preflight_receipt(
                &config,
                &sensors,
                &history,
                LivePreflight::new("budget_exhausted", polls, waited_ms, start_c, end_c),
                None,
            ));
        }
        polls += 1;
        let mut hottest: Option<(String, Milli)> = None;
        let mut first_error: Option<(String, String)> = None;
        for (index, result) in readings.into_iter().enumerate() {
            let label = sensors[index].label();
            if let Some(error) = history[index].observe(label, result, &mut hottest) {
                first_error.get_or_insert_with(|| (label.to_owned(), error));
            }
        }
        if let Some((_, temp)) = &hottest {
            start_c.get_or_insert(*temp);
            end_c = Some(*temp);
        }
        if let Some((node, detail)) = first_error
            && config.on_sensor_error == SensorErrorPolicy::FailClosed
        {
            let trip = LiveTrip {
                node,
                reason: "sensor_error".into(),
                at_s: Milli(waited_ms as i64),
                observed: None,
                limit: None,
                unit: None,
                window_s: None,
                detail: Some(detail),
                gpu_cltm_delta: None,
                recovery: SENSOR_ERROR_RECOVERY.into(),
            };
            return PreflightOutcome::Blocked(preflight_receipt(
                &config,
                &sensors,
                &history,
                LivePreflight::new("blocked", polls, waited_ms, start_c, end_c),
                Some(trip),
            ));
        }
        let Some((hot_node, hot_temp)) = hottest else {
            // Every sensor failed under fail-open; allow collection in degraded mode.
            break "degraded";
        };
        if hot_temp <= config.limits.thermal_preflight_max_c {
            break if polls == 1 { "cool" } else { "cooled" };
        }
        if waited_ms >= cooldown_ms {
            let trip = LiveTrip {
                node: hot_node,
                reason: "preflight_cooldown_timeout".into(),
                at_s: Milli(waited_ms as i64),
                observed: Some(hot_temp),
                limit: Some(config.limits.thermal_preflight_max_c),
                unit: Some("c".into()),
                window_s: None,
                detail: None,
                gpu_cltm_delta: None,
                recovery: LIVE_COOL_FIRST.into(),
            };
            return PreflightOutcome::Blocked(preflight_receipt(
                &config,
                &sensors,
                &history,
                LivePreflight::new("blocked", polls, waited_ms, start_c, end_c),
                Some(trip),
            ));
        }
        let next_poll = (Instant::now() + poll_interval).min(cooldown_deadline);
        sleep_until_interruptible(next_poll, parent_cancelled.as_ref(), deadline);
    };

    let waited_ms = preflight_start.elapsed().as_millis().min(i64::MAX as u128) as u64;
    if let Some(trip) = config.coverage_trip(
        history.iter().any(|node| node.cltm.is_some()),
        Milli(waited_ms as i64),
    ) {
        return PreflightOutcome::Blocked(preflight_receipt(
            &config,
            &sensors,
            &history,
            LivePreflight::new("blocked", polls, waited_ms, start_c, end_c),
            Some(trip),
        ));
    }
    PreflightOutcome::Ready(spawn_monitor(
        config,
        LivePreflight::new(outcome_name, polls, waited_ms, start_c, end_c),
        sensors,
        history,
        parent_cancelled,
        deadline,
    ))
}

struct WorkerShared {
    config: GuardConfig,
    origin: Instant,
    stop_flag: Arc<AtomicBool>,
    stop_state: Arc<(Mutex<bool>, Condvar)>,
    tripped_flag: Arc<AtomicBool>,
    first_trip: Arc<Mutex<Option<LiveTrip>>>,
    trip_tx: Arc<watch::Sender<bool>>,
    parent_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    deadline: Option<Instant>,
}

impl WorkerShared {
    fn record_trip(&self, trip: LiveTrip) {
        {
            let mut slot = self.first_trip.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(trip);
            }
        }
        self.tripped_flag.store(true, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
        let (lock, condvar) = &*self.stop_state;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        condvar.notify_all();
        let _ = self.trip_tx.send(true);
    }

    fn wait_interval(&self, interval: Duration) {
        let target = Instant::now() + interval;
        let target = self
            .deadline
            .map_or(target, |deadline| target.min(deadline));
        let (lock, condvar) = &*self.stop_state;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*stopped && !self.stop_flag.load(Ordering::Acquire) && !(self.parent_cancelled)() {
            let now = Instant::now();
            if now >= target {
                break;
            }
            let slice = target.saturating_duration_since(now).min(SLEEP_SLICE);
            let (guard, _) = condvar
                .wait_timeout(stopped, slice)
                .unwrap_or_else(|e| e.into_inner());
            stopped = guard;
        }
    }
}

fn spawn_monitor(
    config: GuardConfig,
    preflight: LivePreflight,
    sensors: Vec<Box<dyn Sensor>>,
    history: Vec<SensorPreflight>,
    parent_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    deadline: Option<Instant>,
) -> LiveMonitor {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_state = Arc::new((Mutex::new(false), Condvar::new()));
    let tripped_flag = Arc::new(AtomicBool::new(false));
    let first_trip = Arc::new(Mutex::new(None));
    let (trip_tx, trip_rx) = watch::channel(false);
    let shared = Arc::new(WorkerShared {
        config: config.clone(),
        origin: Instant::now(),
        stop_flag: stop_flag.clone(),
        stop_state: stop_state.clone(),
        tripped_flag: tripped_flag.clone(),
        first_trip: first_trip.clone(),
        trip_tx: Arc::new(trip_tx),
        parent_cancelled,
        deadline,
    });
    let mut handles = Vec::with_capacity(sensors.len());
    for (sensor, node) in sensors.into_iter().zip(history) {
        let label = sensor.label().to_owned();
        let shared = shared.clone();
        let handle = thread::spawn(move || sensor_loop(sensor, node, &shared));
        handles.push((label, handle));
    }
    LiveMonitor {
        origin: shared.origin,
        config,
        preflight,
        stop_flag,
        stop_state,
        tripped_flag,
        first_trip,
        trip_rx,
        handles,
    }
}

fn convert_trip(node: String, trip: Trip) -> LiveTrip {
    LiveTrip {
        node,
        reason: trip.reason.to_owned(),
        at_s: trip.at_s,
        observed: Some(trip.observed),
        limit: Some(trip.limit),
        unit: Some(trip.unit.to_owned()),
        window_s: trip.window_s,
        detail: None,
        gpu_cltm_delta: trip.gpu_cltm_delta,
        recovery: LIVE_STOP_AND_COOL.into(),
    }
}

fn sensor_loop(
    mut sensor: Box<dyn Sensor>,
    node: SensorPreflight,
    shared: &WorkerShared,
) -> NodeOutcome {
    let label = sensor.label().to_owned();
    let poll_interval = Duration::from_millis(shared.config.poll_interval_s.0 as u64);
    let base_timeout = Duration::from_millis(shared.config.sensor_timeout_s.0 as u64);
    let mut sensor_errors = node.errors;
    let mut last_sensor_error = node.last_error;
    let baseline = node.cltm.map(|(finished, counters)| {
        let before_start = shared.origin.duration_since(finished).as_millis() as i64;
        (-before_start, counters)
    });
    let mut breaker = Breaker::new(&shared.config.limits, baseline);
    let mut last_t_ms: Option<u64> = None;

    while !shared.stop_flag.load(Ordering::Acquire)
        && !(shared.parent_cancelled)()
        && !shared
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    {
        let poll_cancel = || {
            shared.stop_flag.load(Ordering::Acquire)
                || (shared.parent_cancelled)()
                || shared
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
        };
        let timeout = effective_timeout(base_timeout, shared.deadline);
        let result = sensor.read(timeout, &poll_cancel);
        if shared.stop_flag.load(Ordering::Acquire)
            || (shared.parent_cancelled)()
            || shared
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            break;
        }
        let elapsed_ms = shared.origin.elapsed().as_millis().min(i64::MAX as u128) as u64;
        let decision = result.and_then(|reading| {
            let t_ms = last_t_ms.map_or(elapsed_ms, |prev| elapsed_ms.max(prev + 1));
            last_t_ms = Some(t_ms);
            let sample = Sample {
                t_ms,
                temperature_c: reading.temperature_c,
                power_w: reading.power_w,
                gpu_cltm: reading.gpu_cltm.ok().flatten(),
            };
            match reading
                .gpu_cltm
                .map_err(str::to_owned)
                .and_then(|_| breaker.observe(&sample))
            {
                Err(error) if shared.config.on_sensor_error == SensorErrorPolicy::FailOpen => {
                    // The counter interval is unusable, but temperature and power
                    // can still trip their own thresholds on this same poll.
                    sensor_errors += 1;
                    last_sensor_error = Some(error);
                    Ok(breaker.observe_thresholds(&sample))
                }
                decision => decision,
            }
        });
        match decision {
            Ok(Some(trip)) => {
                shared.record_trip(convert_trip(label.clone(), trip));
                break;
            }
            Ok(None) => {}
            Err(error) => {
                sensor_errors += 1;
                last_sensor_error = Some(error.clone());
                if shared.config.on_sensor_error == SensorErrorPolicy::FailClosed {
                    shared.record_trip(LiveTrip {
                        node: label.clone(),
                        reason: "sensor_error".into(),
                        at_s: Milli(elapsed_ms as i64),
                        observed: None,
                        limit: None,
                        unit: None,
                        window_s: None,
                        detail: Some(error),
                        gpu_cltm_delta: None,
                        recovery: SENSOR_ERROR_RECOVERY.into(),
                    });
                    break;
                }
            }
        }
        shared.wait_interval(poll_interval);
    }

    NodeOutcome {
        gpu_cltm_cap: breaker.gpu_cltm_cap,
        gpu_cltm_intervals: breaker.gpu_cltm_intervals,
        label,
        samples: breaker.samples,
        sum: breaker.sum,
        min: breaker.min,
        max: breaker.max,
        max_power: breaker.max_power,
        max_ramp: breaker.max_ramp,
        sensor_errors,
        last_sensor_error,
    }
}

fn build_receipt(
    config: &GuardConfig,
    preflight: LivePreflight,
    outcomes: Vec<NodeOutcome>,
    trip: Option<LiveTrip>,
) -> RunReceipt {
    let mut samples = 0u64;
    let mut sum = 0i128;
    let mut min = i64::MAX;
    let mut max = i64::MIN;
    let mut max_power: Option<i64> = None;
    let mut max_ramp: Option<(i64, u64)> = None;
    let mut sensor_errors = 0u64;
    let mut last_sensor_error: Option<String> = None;
    let mut nodes = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        if outcome.samples > 0 {
            samples += outcome.samples;
            sum += outcome.sum;
            min = min.min(outcome.min);
            max = max.max(outcome.max);
        }
        if let Some(power) = outcome.max_power {
            max_power = Some(max_power.map_or(power, |current| current.max(power)));
        }
        if let Some((delta, span)) = outcome.max_ramp
            && max_ramp.is_none_or(|(rise, over)| {
                i128::from(delta) * i128::from(over) > i128::from(rise) * i128::from(span)
            })
        {
            max_ramp = Some((delta, span));
        }
        sensor_errors += outcome.sensor_errors;
        if let Some(error) = &outcome.last_sensor_error {
            last_sensor_error = Some(error.clone());
        }
        nodes.push(outcome.summary());
    }
    let observed = samples > 0;
    RunReceipt {
        version: 1,
        kind: "thermal-guard-live-v1".into(),
        scope: LIVE_SCOPE.into(),
        on_sensor_error: config.on_sensor_error,
        poll_interval_s: config.poll_interval_s,
        sensor_timeout_s: config.sensor_timeout_s,
        config: config.limits.clone(),
        preflight,
        samples,
        sensor_errors,
        last_sensor_error,
        min_c: observed.then_some(Milli(min)),
        max_c: observed.then_some(Milli(max)),
        avg_c: observed.then(|| nearest(sum, i128::from(samples))),
        max_ramp_c_per_s: max_ramp
            .map(|(delta, span)| nearest(i128::from(delta) * 1000, i128::from(span))),
        max_power_w: max_power.map(Milli),
        tripped: trip.is_some(),
        trip_reason: trip.as_ref().map(|trip| trip.reason.clone()),
        trip,
        nodes,
    }
}

pub fn format_run_summary(receipt: &RunReceipt) -> String {
    let mut text = String::new();
    if let Some(trip) = &receipt.trip {
        match (trip.gpu_cltm_delta, trip.observed, trip.limit, trip.unit.as_deref()) {
            (Some(delta), _, _, _) => text.push_str(&format!(
                "Thermal guard TRIPPED ({}): {} at {} s: {}\nRecovery: {}\n",
                trip.node, trip.reason, trip.at_s, delta.observation(trip.window_s), trip.recovery
            )),
            (None, Some(observed), Some(limit), Some(unit)) => text.push_str(&format!(
                "Thermal guard TRIPPED ({}): {} at {} s: observed {} {unit}, limit {} {unit}\nRecovery: {}\n",
                trip.node, trip.reason, trip.at_s, observed, limit, trip.recovery
            )),
            _ => text.push_str(&format!(
                "Thermal guard TRIPPED ({}): {} at {} s: {}\nRecovery: {}\n",
                trip.node,
                trip.reason,
                trip.at_s,
                OrNull(trip.detail.as_deref()),
                trip.recovery
            )),
        }
    }
    text.push_str(&format!(
        "Thermal pre-flight: {}; {} polls; waited {} s; start {} C, end {} C\n",
        receipt.preflight.outcome,
        receipt.preflight.polls,
        receipt.preflight.waited_s,
        OrNull(receipt.preflight.start_c),
        OrNull(receipt.preflight.end_c)
    ));
    text.push_str(&format!(
        "Thermal in-flight: {} samples ({} sensor errors); temperature min {} C, avg {} C, max {} C; max ramp {} C/s; max power {} W\n",
        receipt.samples,
        receipt.sensor_errors,
        OrNull(receipt.min_c),
        OrNull(receipt.avg_c),
        OrNull(receipt.max_c),
        OrNull(receipt.max_ramp_c_per_s),
        OrNull(receipt.max_power_w)
    ));
    for node in &receipt.nodes {
        if let Some(cap) = node.gpu_cltm_cap {
            text.push_str(&format!("{}: {cap}\n", node.label));
        }
    }
    text
}
