use super::*;

fn limits() -> Limits {
    Limits {
        thermal_on_gpu_cap: GpuCapPolicy::Record,
        thermal_preflight_max_c: Milli(78_000),
        thermal_cooldown_timeout_s: Milli(300_000),
        thermal_abort_c: Milli(82_000),
        power_abort_w: None,
        thermal_ramp_abort_c_per_s: Milli(250),
        thermal_ramp_window_s: Milli(10_000),
        thermal_ramp_arm_c: Milli(78_000),
    }
}

fn sample(t_ms: u64, temperature: i64, power: Option<i64>) -> Sample {
    Sample {
        t_ms,
        temperature_c: Milli(temperature),
        power_w: power.map(Milli),
        gpu_cltm: None,
    }
}

fn steady(temperatures: &[i64], step_ms: u64) -> Vec<Sample> {
    temperatures
        .iter()
        .enumerate()
        .map(|(index, temperature)| sample(index as u64 * step_ms, *temperature, None))
        .collect()
}

#[test]
fn apple_cltm_first_live_interval_includes_the_nodes_preflight_sample() {
    // This probe finished 300 ms before the last node opened the gate.
    let limits = Limits {
        thermal_on_gpu_cap: GpuCapPolicy::Stop,
        ..limits()
    };
    let prior = CltmCounters {
        capped_ticks: 20,
        uncapped_ticks: 80,
    };
    let mut breaker = Breaker::new(&limits, Some((-300, prior)));
    let mut first = sample(50, 85_000, None);
    first.gpu_cltm = Some(CltmCounters {
        capped_ticks: 21,
        uncapped_ticks: 99,
    });
    let trip = breaker.observe(&first).unwrap().unwrap();
    assert_eq!(trip.reason, "apple_gpu_cltm");
    assert_eq!(trip.at_s, Milli(50));
    assert_eq!(trip.window_s, Some(Milli(350)));
    assert_eq!(trip.observed, Milli(5_000));
    assert_eq!(breaker.max, 85_000);
}

/// Reconstructed from the two recorded endpoints, 49 W / 80 C and 68.9 W / 85 C
/// seventeen seconds later, as a linear one-second trace; not a recorded trace.
fn incident() -> Vec<Sample> {
    (0..=17)
        .map(|second: i64| {
            sample(
                second as u64 * 1000,
                80_000 + (5000 * second + 8) / 17,
                Some(49_000 + (19_900 * second + 8) / 17),
            )
        })
        .collect()
}

#[test]
fn cool_run_records_telemetry_without_a_trip() {
    let trace: Vec<_> = (0..120)
        .map(|second: i64| {
            sample(
                second as u64 * 1000,
                60_000 + (second % 3) * 1000,
                Some(40_000 + second * 100),
            )
        })
        .collect();
    let receipt = replay(&limits(), &trace).unwrap();
    assert!(!receipt.tripped);
    assert_eq!((receipt.trip_reason, &receipt.trip), (None, &None));
    assert_eq!(receipt.preflight.outcome, "cool");
    assert_eq!(receipt.samples, 119);
    assert_eq!(receipt.min_c, Some(Milli(60_000)));
    assert_eq!(receipt.max_c, Some(Milli(62_000)));
    assert_eq!(receipt.avg_c, Some(Milli(61_008)));
    assert_eq!(receipt.max_power_w, Some(Milli(51_900)));
    // Any three consecutive samples of a period-three flicker share one median.
    assert_eq!(receipt.max_ramp_c_per_s, Some(Milli(0)));
}

#[test]
fn single_sample_glitches_never_trip_the_ramp_rule() {
    for glitch in [81_900, 60_000] {
        let mut temperatures = vec![79_000; 40];
        temperatures[0] = 78_000;
        temperatures[20] = glitch;
        let receipt = replay(&limits(), &steady(&temperatures, 1000)).unwrap();
        assert!(!receipt.tripped, "glitch to {glitch}");
        assert_eq!(receipt.max_ramp_c_per_s, Some(Milli(0)));
        assert_eq!(
            receipt.min_c.unwrap().min(receipt.max_c.unwrap()),
            Milli(glitch.min(79_000))
        );
    }
    // Two consecutive hot samples are a rise, not a glitch.
    let mut temperatures = vec![78_000; 40];
    temperatures[20..].fill(81_500);
    let receipt = replay(&limits(), &steady(&temperatures, 1000)).unwrap();
    assert_eq!(receipt.trip_reason, Some("ramp_rate"));
}

#[test]
fn incident_replay_trips_the_ceiling_ten_seconds_before_the_recorded_shutdown() {
    let mut limits = limits();
    limits.thermal_preflight_max_c = Milli(80_000);
    let receipt = replay(&limits, &incident()).unwrap();
    let trip = receipt.trip.as_ref().unwrap();
    assert_eq!(receipt.trip_reason, Some("temperature_ceiling"));
    assert_eq!(
        (trip.at_s, trip.observed, trip.limit, trip.unit),
        (Milli(7000), Milli(82_059), Milli(82_000), "c")
    );
    assert_eq!(receipt.samples, 7);
    assert_eq!(receipt.min_c, Some(Milli(80_294)));
    assert_eq!(receipt.max_c, Some(Milli(82_059)));
    assert_eq!(receipt.max_power_w, Some(Milli(57_194)));
    assert!(trip.recovery.contains("fresh directory"));
}

#[test]
fn incident_ramp_is_caught_below_its_average_rate_and_missed_above_it() {
    let mut limits = limits();
    limits.thermal_preflight_max_c = Milli(80_000);
    limits.thermal_abort_c = Milli(90_000);
    let receipt = replay(&limits, &incident()).unwrap();
    let trip = receipt.trip.as_ref().unwrap();
    assert_eq!(trip.reason, "ramp_rate");
    assert_eq!(
        (trip.at_s, trip.observed, trip.limit, trip.window_s),
        (Milli(13_000), Milli(294), Milli(250), Some(Milli(10_000)))
    );
    // Five degrees in seventeen seconds is 0.294 C/s: a 0.30 or 0.35 limit never sees it.
    for above in [300, 350] {
        limits.thermal_ramp_abort_c_per_s = Milli(above);
        let receipt = replay(&limits, &incident()).unwrap();
        assert!(!receipt.tripped);
        assert_eq!(receipt.max_ramp_c_per_s, Some(Milli(294)));
    }
}

#[test]
fn default_gate_refuses_to_start_the_incident() {
    let mut limits = limits();
    limits.thermal_cooldown_timeout_s = Milli(0);
    let receipt = replay(&limits, &incident()).unwrap();
    let trip = receipt.trip.as_ref().unwrap();
    assert_eq!(trip.reason, "preflight_cooldown_timeout");
    assert_eq!((trip.observed, trip.limit), (Milli(80_000), Milli(78_000)));
    assert_eq!(receipt.preflight.outcome, "blocked");
    assert_eq!((receipt.preflight.polls, receipt.samples), (1, 0));
    assert_eq!((receipt.min_c, receipt.max_ramp_c_per_s), (None, None));
}

#[test]
fn cooldown_proceeds_once_cool_and_fails_fast_when_it_stays_hot() {
    let mut limits = limits();
    limits.thermal_cooldown_timeout_s = Milli(30_000);
    let cooling = steady(
        &[81_000, 80_000, 79_000, 78_500, 77_000, 75_000, 75_000],
        5000,
    );
    let receipt = replay(&limits, &cooling).unwrap();
    assert!(!receipt.tripped);
    assert_eq!(
        receipt.preflight,
        Preflight {
            outcome: "cooled",
            polls: 5,
            waited_s: Milli(20_000),
            start_c: Milli(81_000),
            end_c: Milli(77_000),
        }
    );
    assert_eq!(receipt.samples, 2);

    let receipt = replay(&limits, &steady(&[81_000; 12], 5000)).unwrap();
    let trip = receipt.trip.as_ref().unwrap();
    assert_eq!(trip.reason, "preflight_cooldown_timeout");
    assert_eq!(trip.at_s, Milli(30_000));
    assert_eq!((receipt.preflight.polls, receipt.samples), (7, 0));
    assert!(trip.recovery.contains("No request would be dispatched"));

    // A trace that stops mid-cooldown supports no decision.
    assert!(replay(&limits, &steady(&[81_000; 3], 5000)).is_err());
}

#[test]
fn warmup_below_the_arming_temperature_and_power_ceiling_boundaries() {
    // One degree per second from cold is a warm-up, not a runaway.
    let warming: Vec<i64> = (0..30).map(|second| 40_000 + second * 1000).collect();
    let receipt = replay(&limits(), &steady(&warming, 1000)).unwrap();
    assert!(!receipt.tripped);
    assert_eq!(receipt.max_ramp_c_per_s, Some(Milli(1000)));

    let mut limits = limits();
    limits.power_abort_w = Some(Milli(65_000));
    let trace = [
        sample(0, 70_000, Some(60_000)),
        sample(1000, 70_000, Some(64_999)),
        sample(2000, 70_000, Some(65_000)),
        sample(3000, 70_000, Some(90_000)),
    ];
    let receipt = replay(&limits, &trace).unwrap();
    let trip = receipt.trip.as_ref().unwrap();
    assert_eq!(
        (trip.reason, trip.at_s, trip.unit),
        ("power_ceiling", Milli(2000), "w")
    );
    assert_eq!(receipt.max_power_w, Some(Milli(65_000)));
}

#[test]
fn decimals_parse_exactly_and_reject_ambiguous_text() {
    for (text, value) in [
        ("82", 82_000),
        ("0.25", 250),
        ("68.9", 68_900),
        ("-0.05", -50),
    ] {
        assert_eq!(text.parse::<Milli>().unwrap(), Milli(value));
        assert_eq!(Milli(value).to_string(), text);
    }
    for text in ["", "82.", ".5", "1.2345", "1e3", "+1", "8 2", "nan"] {
        assert!(text.parse::<Milli>().is_err(), "{text}");
    }
    assert_eq!(serde_json::to_string(&Milli(68_900)).unwrap(), "68.9");
    assert_eq!(
        serde_json::from_str::<Milli>("68.9").unwrap(),
        Milli(68_900)
    );
    let mut invalid = limits();
    invalid.thermal_preflight_max_c = invalid.thermal_abort_c;
    assert!(replay(&invalid, &incident()).is_err());
}

struct MockSensor {
    label: String,
    readings: VecDeque<Result<live::Reading>>,
    fallback: Result<live::Reading>,
}

impl MockSensor {
    fn boxed(
        label: &str,
        readings: Vec<Result<live::Reading>>,
        fallback: Result<live::Reading>,
    ) -> Box<dyn live::Sensor> {
        Box::new(Self {
            label: label.into(),
            readings: readings.into(),
            fallback,
        })
    }
}

impl live::Sensor for MockSensor {
    fn label(&self) -> &str {
        &self.label
    }

    fn read(
        &mut self,
        _timeout: std::time::Duration,
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<live::Reading> {
        self.readings
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone())
    }
}

fn reading(temp_c: i64, power_w: Option<i64>) -> Result<live::Reading> {
    Ok(live::Reading {
        temperature_c: Milli(temp_c),
        power_w: power_w.map(Milli),
        gpu_cltm: Ok(None),
    })
}

fn live_config(policy: live::SensorErrorPolicy) -> GuardConfig {
    GuardArgs {
        thermal_guard: true,
        thermal_poll_interval_s: Some(Milli(50)),
        thermal_sensor_timeout_s: Some(Milli(500)),
        thermal_on_sensor_error: Some(policy),
        thermal_cooldown_timeout_s: Some(Milli(1_000)),
        ..GuardArgs::default()
    }
    .resolve()
    .unwrap()
    .unwrap()
}

#[test]
fn sensor_csv_parser_handles_nvidia_smi_variants_and_rejects_bad_output() {
    assert_eq!(
        live::parse_sensor_reading(b"74, 48.50\n").unwrap(),
        live::Reading {
            temperature_c: Milli(74_000),
            power_w: Some(Milli(48_500)),
            gpu_cltm: Ok(None),
        }
    );
    assert_eq!(
        live::parse_sensor_reading(b"74.25, [N/A]\r\n").unwrap(),
        live::Reading {
            temperature_c: Milli(74_250),
            power_w: None,
            gpu_cltm: Ok(None),
        }
    );
    assert_eq!(
        live::parse_sensor_reading(b"71, [Not Supported]\n79.5, 62.75\n").unwrap(),
        live::Reading {
            temperature_c: Milli(79_500),
            power_w: Some(Milli(62_750)),
            gpu_cltm: Ok(None),
        }
    );
    assert_eq!(
        live::parse_sensor_reading(b"63.1256\n").unwrap(),
        live::Reading {
            temperature_c: Milli(63_126),
            power_w: None,
            gpu_cltm: Ok(None),
        }
    );
    for bad in [
        &b""[..],
        b"   \n",
        b"\xff\xfe",
        b"Failed to initialize NVML\n",
        b"74, badpower\n",
        b"74, 50, extra\n",
        b"250, 50\n",
        b"-60, 50\n",
        b"70, -1\n",
        b"70, 200000\n",
    ] {
        assert!(live::parse_sensor_reading(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn apple_cltm_probe_requires_complete_unsigned_single_sensor_counters() {
    let snapshot = live::parse_sensor_reading(br#"{"temperature_c":75.125,"power_w":170,"gpu_cltm":{"capped_ticks":9,"uncapped_ticks":91}}"#).unwrap();
    assert_eq!(snapshot.temperature_c, Milli(75_125));
    assert_eq!(snapshot.power_w, Some(Milli(170_000)));
    assert_eq!(snapshot.gpu_cltm.unwrap().unwrap().capped_ticks, 9);
    for malformed in [
        r#"{"temperature_c":70}"#,
        r#"{"temperature_c":70,"gpu_cltm":{"uncapped_ticks":3}}"#,
        r#"{"temperature_c":70,"gpu_cltm":{"capped_ticks":1.5,"uncapped_ticks":3}}"#,
        r#"{"temperature_c":70,"gpu_cltm":{"capped_ticks":0,"uncapped_ticks":3,"extra":1}}"#,
    ] {
        let partial = live::parse_sensor_reading(malformed.as_bytes()).unwrap();
        assert!(partial.gpu_cltm.is_err(), "{malformed}");
        assert_eq!(partial.temperature_c, Milli(70_000));
    }
    for malformed in [
        r#"{"temperature_c":151,"gpu_cltm":{"capped_ticks":0,"uncapped_ticks":3}}"#,
        r#"{"temperature_c":70,"power_w":-1,"gpu_cltm":{"capped_ticks":0,"uncapped_ticks":3}}"#,
    ] {
        assert!(
            live::parse_sensor_reading(malformed.as_bytes()).is_err(),
            "{malformed}"
        );
    }
}

#[test]
fn guard_args_opt_in_and_sensor_label_parsing() {
    assert!(GuardArgs::default().resolve().unwrap().is_none());

    let default_guard = GuardArgs {
        thermal_guard: true,
        ..GuardArgs::default()
    }
    .resolve()
    .unwrap()
    .unwrap();
    assert_eq!(
        default_guard.on_sensor_error,
        live::SensorErrorPolicy::FailClosed
    );
    assert_eq!(default_guard.preflight_view().nodes, vec!["local"]);

    let multi = GuardArgs {
        thermal_sensor_cmd: vec![
            "node-a=echo 70, 40".into(),
            "nvidia-smi --query-gpu=temperature.gpu,power.draw --format=csv,noheader,nounits"
                .into(),
        ],
        power_abort_w: Some(Milli(65_000)),
        ..GuardArgs::default()
    }
    .resolve()
    .unwrap()
    .unwrap();
    assert_eq!(multi.preflight_view().nodes, vec!["node-a", "sensor-1"]);
    assert_eq!(multi.limits.power_abort_w, Some(Milli(65_000)));

    let duplicate = GuardArgs {
        thermal_sensor_cmd: vec!["peer=echo 70".into(), "peer=echo 71".into()],
        ..GuardArgs::default()
    };
    assert!(duplicate.resolve().is_err());

    let bad_interval = GuardArgs {
        thermal_guard: true,
        thermal_poll_interval_s: Some(Milli(10)),
        ..GuardArgs::default()
    };
    assert!(bad_interval.resolve().is_err());
}

#[test]
fn multi_node_mock_sensors_cool_down_and_trip_per_node() {
    let config = live_config(live::SensorErrorPolicy::FailClosed);
    let sensors = vec![
        MockSensor::boxed(
            "node-a",
            vec![reading(65_000, Some(40_000))],
            reading(65_000, Some(40_000)),
        ),
        MockSensor::boxed(
            "node-b",
            vec![
                reading(80_000, Some(48_000)),
                reading(76_000, Some(44_000)),
                reading(79_000, Some(52_000)),
                reading(83_000, Some(68_000)),
            ],
            reading(83_000, Some(68_000)),
        ),
    ];
    let cancelled = std::sync::Arc::new(|| false);
    let monitor = match live::start_with_sensors(config, sensors, cancelled, None) {
        PreflightOutcome::Ready(monitor) => monitor,
        _ => panic!("expected preflight to cool down and succeed"),
    };
    let mut rx = monitor.subscribe();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            rx.wait_for(|tripped| *tripped),
        )
        .await
        .unwrap()
        .unwrap();
    });
    assert!(monitor.tripped());
    let receipt = monitor.finish(true);
    assert_eq!(receipt.preflight.outcome, "cooled");
    assert_eq!(receipt.preflight.polls, 2);
    assert_eq!(receipt.preflight.start_c, Some(Milli(80_000)));
    assert_eq!(receipt.preflight.end_c, Some(Milli(76_000)));
    assert!(receipt.tripped);
    assert_eq!(receipt.trip_reason.as_deref(), Some("temperature_ceiling"));
    let trip = receipt.trip.as_ref().unwrap();
    assert_eq!(trip.node, "node-b");
    assert_eq!(trip.observed, Some(Milli(83_000)));
    assert_eq!(receipt.nodes.len(), 2);
}

#[test]
fn sensor_error_policies_and_preflight_interruption_behave_deterministically() {
    let closed = live_config(live::SensorErrorPolicy::FailClosed);
    let failing = vec![MockSensor::boxed(
        "local",
        vec![],
        Err("probe failed".into()),
    )];
    match live::start_with_sensors(closed, failing, std::sync::Arc::new(|| false), None) {
        PreflightOutcome::Blocked(receipt) => {
            assert!(receipt.tripped);
            assert_eq!(receipt.trip_reason.as_deref(), Some("sensor_error"));
            assert_eq!(receipt.preflight.outcome, "blocked");
            assert_eq!(receipt.sensor_errors, 1);
            assert_eq!(receipt.preflight.start_c, None);
        }
        _ => panic!("expected fail-closed preflight block"),
    }

    let open = live_config(live::SensorErrorPolicy::FailOpen);
    let failing = vec![MockSensor::boxed(
        "local",
        vec![],
        Err("probe failed".into()),
    )];
    match live::start_with_sensors(open, failing, std::sync::Arc::new(|| false), None) {
        PreflightOutcome::Ready(monitor) => {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let receipt = monitor.finish(true);
            assert!(!receipt.tripped);
            assert_eq!(receipt.preflight.outcome, "degraded");
            assert!(receipt.sensor_errors >= 1);
            assert!(receipt.last_sensor_error.is_some());
        }
        _ => panic!("expected fail-open preflight to proceed in degraded mode"),
    }

    // Parent interrupt during cooldown returns Interrupted, not Blocked.
    let mut cfg = live_config(live::SensorErrorPolicy::FailClosed);
    cfg.limits.thermal_cooldown_timeout_s = Milli(10_000);
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let trigger = flag.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        trigger.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let hot = vec![MockSensor::boxed(
        "local",
        vec![],
        reading(81_000, Some(50_000)),
    )];
    match live::start_with_sensors(
        cfg,
        hot,
        std::sync::Arc::new(move || flag.load(std::sync::atomic::Ordering::SeqCst)),
        None,
    ) {
        PreflightOutcome::Interrupted(receipt) => {
            assert!(!receipt.tripped);
            assert_eq!(receipt.preflight.outcome, "interrupted");
        }
        _ => panic!("expected Interrupted outcome"),
    }
}
