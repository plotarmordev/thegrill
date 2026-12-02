use super::*;

fn limits() -> Limits {
    Limits {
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
    }
}

fn steady(temperatures: &[i64], step_ms: u64) -> Vec<Sample> {
    temperatures
        .iter()
        .enumerate()
        .map(|(index, temperature)| sample(index as u64 * step_ms, *temperature, None))
        .collect()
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
