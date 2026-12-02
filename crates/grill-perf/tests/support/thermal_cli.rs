use super::*;

fn trace(temp: &Temp, name: &str, samples: Value) -> PathBuf {
    let path = temp.path(name);
    fs::write(
        &path,
        serde_json::to_vec(&json!({"version":1,"samples":samples})).unwrap(),
    )
    .unwrap();
    path
}

fn replay(path: &Path, flags: &[&str]) -> Output {
    cli()
        .args(["thermal", "replay"])
        .arg(path)
        .args(flags)
        .output()
        .unwrap()
}

/// Linear reconstruction of the two recorded endpoints; not a recorded trace.
fn incident() -> Value {
    Value::Array(
        (0..=17)
            .map(|second| {
                let elapsed = f64::from(second) / 17.0;
                json!({"t_ms":second * 1000,"temperature_c":80.0 + 5.0 * elapsed,"power_w":49.0 + 19.9 * elapsed})
            })
            .collect(),
    )
}

#[test]
fn thermal_replay_trips_on_the_incident_with_a_distinct_exit_and_structured_reason() {
    let temp = Temp::new();
    let path = trace(&temp, "incident.json", incident());
    let output = replay(&path, &["--thermal-preflight-max-c", "80", "--json"]);
    assert_eq!(output.status.code(), Some(4));
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["kind"], "thermal-guard-replay-v1");
    assert_eq!(receipt["tripped"], true);
    assert_eq!(receipt["trip_reason"], "temperature_ceiling");
    assert_eq!(receipt["trip"]["at_s"], 7.0);
    assert_eq!(receipt["trip"]["observed"], 82.059);
    assert_eq!(receipt["trip"]["limit"], 82.0);
    assert_eq!(receipt["samples"], 7);
    assert_eq!(receipt["max_c"], 82.059);
    assert_eq!(receipt["max_power_w"], 57.194);
    assert_eq!(receipt["config"]["thermal_abort_c"], 82.0);
    assert!(receipt["config"]["power_abort_w"].is_null());

    // With the default 78 C gate the incident never starts.
    let output = replay(&path, &["--thermal-cooldown-timeout-s", "0"]);
    assert_eq!(output.status.code(), Some(4));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.starts_with(
            "TRIPPED: preflight_cooldown_timeout at 0 s: observed 80 c, limit 78 c\nRecovery: No request would be dispatched."
        ),
        "{text}"
    );
    assert!(text.contains("In-flight: 0 samples; temperature min null C"));
}

#[test]
fn thermal_replay_passes_a_cool_trace_and_rejects_unusable_input() {
    let temp = Temp::new();
    let cool = trace(
        &temp,
        "cool.json",
        Value::Array(
            (0..30)
                .map(|second| json!({"t_ms":second * 1000,"temperature_c":61}))
                .collect(),
        ),
    );
    let output = replay(&cool, &["--json"]);
    assert_eq!(output.status.code(), Some(0));
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["tripped"], false);
    assert!(receipt["trip"].is_null() && receipt["trip_reason"].is_null());
    assert_eq!(receipt["preflight"]["outcome"], "cool");
    assert_eq!(receipt["samples"], 29);
    assert_eq!(receipt["avg_c"], 61.0);
    assert!(receipt["max_power_w"].is_null());

    for (name, samples) in [
        ("empty.json", json!([])),
        (
            "unordered.json",
            json!([{"t_ms":0,"temperature_c":70},{"t_ms":0,"temperature_c":70}]),
        ),
        ("implausible.json", json!([{"t_ms":0,"temperature_c":900}])),
        (
            "extra.json",
            json!([{"t_ms":0,"temperature_c":70,"command":"sensor"}]),
        ),
    ] {
        let output = replay(&trace(&temp, name, samples), &["--json"]);
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert!(output.stdout.is_empty(), "{name}");
    }
    let output = replay(&cool, &["--thermal-preflight-max-c", "82"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
}
