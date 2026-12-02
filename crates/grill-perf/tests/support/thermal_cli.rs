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

fn write_script(temp: &Temp, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = temp.path(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn scripted_sensor(temp: &Temp, name: &str, lines: &[&str]) -> String {
    let data = temp.path(&format!("{name}.data"));
    let state = temp.path(&format!("{name}.count"));
    fs::write(&data, format!("{}\n", lines.join("\n"))).unwrap();
    let script = write_script(
        temp,
        &format!("{name}.sh"),
        &format!(
            "#!/bin/sh\nc=0\nif [ -f '{s}' ]; then c=$(cat '{s}'); fi\nc=$((c + 1))\necho \"$c\" > '{s}'\ntotal=$(wc -l < '{d}' | tr -d ' ')\nif [ \"$c\" -gt \"$total\" ]; then c=\"$total\"; fi\nsed -n \"${{c}}p\" '{d}'\n",
            s = state.display(),
            d = data.display()
        ),
    );
    script.to_string_lossy().into_owned()
}

fn run_with_flags(temp: &Temp, server: &Server, name: &str, wl: &Value, extra: &[&str]) -> Output {
    let input = temp.path(&format!("{name}-wl.json"));
    fs::write(&input, serde_json::to_vec(wl).unwrap()).unwrap();
    cli()
        .arg("run")
        .arg(input)
        .args([
            "--endpoint",
            &server.endpoint,
            "--model",
            "fixture-model",
            "--local-http",
            "--json",
            "--out",
        ])
        .arg(temp.path(name))
        .args(extra)
        .output()
        .unwrap()
}

fn slow_streaming(mut stream: TcpStream, _: usize, _: Value) {
    header(&mut stream, "text/event-stream");
    frame(
        &mut stream,
        json!({"id":"fixture","choices":[{"index":0,"delta":{"role":"assistant"}}]}),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if stream
            .write_all(b"data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\n")
            .is_err()
        {
            break;
        }
        let _ = stream.flush();
        thread::sleep(Duration::from_millis(40));
    }
}

#[test]
fn default_run_omits_thermal_block_and_cool_guarded_run_populates_it() {
    let temp = Temp::new();
    let server = Server::new(normal);
    let wl = workload(1, 0, 2);

    // Without thermal flags: receipt schema has no `thermal` key.
    let plain = run_with_flags(&temp, &server, "plain", &wl, &[]);
    successful(&plain);
    let plain_summary: Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert!(plain_summary.get("thermal").is_none());
    let plain_disk = value(temp.path("plain").join("run.json"));
    assert!(plain_disk.get("thermal").is_none());

    // Preflight omits `thermal` by default and includes it when enabled.
    let wl_path = temp.path("plain-wl.json");
    let pre_off = cli()
        .arg("preflight")
        .arg(&wl_path)
        .args([
            "--endpoint",
            &server.endpoint,
            "--model",
            "fixture-model",
            "--local-http",
        ])
        .output()
        .unwrap();
    successful(&pre_off);
    assert!(
        serde_json::from_slice::<Value>(&pre_off.stdout)
            .unwrap()
            .get("thermal")
            .is_none()
    );
    let pre_on = cli()
        .arg("preflight")
        .arg(&wl_path)
        .args([
            "--endpoint",
            &server.endpoint,
            "--model",
            "fixture-model",
            "--local-http",
            "--thermal-guard",
        ])
        .output()
        .unwrap();
    successful(&pre_on);
    assert_eq!(
        serde_json::from_slice::<Value>(&pre_on.stdout).unwrap()["thermal"]["nodes"],
        json!(["local"])
    );

    // Cool guarded run completes cleanly with `thermal` receipt populated.
    let sensor = scripted_sensor(&temp, "cool", &["62.5, 41.2"]);
    let guarded = run_with_flags(
        &temp,
        &server,
        "cool-run",
        &wl,
        &[
            "--thermal-sensor-cmd",
            &sensor,
            "--thermal-poll-interval-s",
            "0.05",
        ],
    );
    successful(&guarded);
    let summary: Value = serde_json::from_slice(&guarded.stdout).unwrap();
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["thermal"]["tripped"], false);
    assert_eq!(summary["thermal"]["preflight"]["outcome"], "cool");
    assert!(summary["thermal"]["samples"].as_u64().unwrap() >= 1);
    assert_eq!(summary["thermal"]["min_c"], 62.5);
    assert_eq!(summary["thermal"]["max_c"], 62.5);
    assert_eq!(summary["thermal"]["max_power_w"], 41.2);
    assert_eq!(value(temp.path("cool-run").join("run.json")), summary);
    assert_eq!(
        value(temp.path("cool-run").join("session-000000/run.json")),
        summary
    );
}

#[test]
fn preflight_cooldown_proceeds_when_cool_and_blocks_without_traffic_when_hot() {
    let temp = Temp::new();
    let wl = workload(1, 0, 1);

    // Starts hot (81 C), cools to 75 C -> proceeds cleanly.
    let cooling_server = Server::new(normal);
    let cooling = scripted_sensor(&temp, "cooling", &["81, 50", "79, 47", "75, 42"]);
    let output = run_with_flags(
        &temp,
        &cooling_server,
        "cooled-run",
        &wl,
        &[
            "--thermal-sensor-cmd",
            &cooling,
            "--thermal-preflight-max-c",
            "78",
            "--thermal-cooldown-timeout-s",
            "5",
            "--thermal-poll-interval-s",
            "0.05",
        ],
    );
    successful(&output);
    let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["thermal"]["preflight"]["outcome"], "cooled");
    assert_eq!(summary["thermal"]["preflight"]["polls"], 3);
    assert_eq!(summary["thermal"]["preflight"]["start_c"], 81.0);
    assert_eq!(summary["thermal"]["preflight"]["end_c"], 75.0);
    assert_eq!(cooling_server.count.load(Ordering::SeqCst), 1);

    // Stays hot past cooldown timeout -> exits 4 with zero workload requests dispatched.
    let blocked_server = Server::new(normal);
    let hot = scripted_sensor(&temp, "always-hot", &["81, 50"]);
    let blocked = run_with_flags(
        &temp,
        &blocked_server,
        "blocked-run",
        &wl,
        &[
            "--thermal-sensor-cmd",
            &hot,
            "--thermal-preflight-max-c",
            "78",
            "--thermal-cooldown-timeout-s",
            "0.15",
            "--thermal-poll-interval-s",
            "0.05",
        ],
    );
    assert_eq!(blocked.status.code(), Some(4));
    assert_eq!(blocked_server.count.load(Ordering::SeqCst), 0);
    let summary: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert_eq!(summary["status"], "stopped-by-thermal-guard");
    assert_eq!(summary["published_waves"], 0);
    assert_eq!(summary["thermal"]["tripped"], true);
    assert_eq!(
        summary["thermal"]["trip_reason"],
        "preflight_cooldown_timeout"
    );
    assert_eq!(summary["thermal"]["preflight"]["outcome"], "blocked");
    assert_eq!(value(temp.path("blocked-run").join("run.json")), summary);
}

#[test]
fn inflight_thermal_spike_ramp_and_power_abort_and_preserve_partial_receipt() {
    let temp = Temp::new();
    let mut wl = workload(1, 0, 3);
    wl["limits"]["total_ms"] = json!(15_000);
    wl["limits"]["idle_ms"] = json!(5_000);

    // 04:46-style spike: cool preflight, then 80 -> 85 C linear ramp in flight.
    let server = Server::new(slow_streaming);
    let mut spike_lines = vec!["76, 45".to_owned()];
    for step in 0..=17 {
        let t = 80.0 + 5.0 * f64::from(step) / 17.0;
        let p = 49.0 + 19.9 * f64::from(step) / 17.0;
        spike_lines.push(format!("{t:.3}, {p:.3}"));
    }
    let spike_refs: Vec<&str> = spike_lines.iter().map(String::as_str).collect();
    let spike = scripted_sensor(&temp, "spike", &spike_refs);
    let started = Instant::now();
    let output = run_with_flags(
        &temp,
        &server,
        "spike-run",
        &wl,
        &[
            "--thermal-sensor-cmd",
            &spike,
            "--thermal-poll-interval-s",
            "0.05",
        ],
    );
    let elapsed = started.elapsed();
    assert_eq!(output.status.code(), Some(4));
    assert!(
        elapsed < Duration::from_secs(8),
        "cancellation waited for request timeout: {elapsed:?}"
    );
    let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["status"], "stopped-by-thermal-guard");
    assert_eq!(summary["published_waves"], 1);
    assert_eq!(summary["thermal"]["tripped"], true);
    assert_eq!(summary["thermal"]["trip_reason"], "temperature_ceiling");
    assert!(summary["thermal"]["trip"]["observed"].as_f64().unwrap() >= 82.0);
    assert_eq!(summary["thermal"]["trip"]["limit"], 82.0);
    assert_eq!(value(temp.path("spike-run").join("run.json")), summary);
    assert_eq!(
        wave(&temp, "spike-run", 0)["attempts"][0]["status"],
        "interrupted"
    );
    assert!(!temp.path("spike-run").join("wave-000001").exists());

    // Retained partial run loads cleanly through offline compare (no lifecycle error).
    let compare = cli()
        .args(["compare"])
        .arg(temp.path("spike-run"))
        .arg(temp.path("spike-run"))
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(compare.status.code(), Some(2));

    // In-flight ramp trip (ceiling raised to 90 C, armed at 78 C).
    let ramp = scripted_sensor(
        &temp,
        "ramp",
        &[
            "76, 45", "78, 50", "78.5, 51", "79, 52", "79.5, 53", "80, 54", "80.5, 55", "81, 56",
            "81.5, 57", "82, 58", "82.5, 59", "83, 60",
        ],
    );
    let ramp_out = run_with_flags(
        &temp,
        &server,
        "ramp-run",
        &wl,
        &[
            "--thermal-sensor-cmd",
            &ramp,
            "--thermal-abort-c",
            "90",
            "--thermal-ramp-window-s",
            "0.15",
            "--thermal-ramp-abort-c-per-s",
            "0.25",
            "--thermal-poll-interval-s",
            "0.05",
        ],
    );
    assert_eq!(ramp_out.status.code(), Some(4));
    let ramp_summary: Value = serde_json::from_slice(&ramp_out.stdout).unwrap();
    assert_eq!(ramp_summary["status"], "stopped-by-thermal-guard");
    assert_eq!(ramp_summary["thermal"]["trip_reason"], "ramp_rate");

    // Multi-node power ceiling trip on labeled peer `node-b`.
    let node_a = scripted_sensor(&temp, "node-a", &["64, 38"]);
    let node_b = scripted_sensor(&temp, "node-b", &["68, 45", "69, 55", "70, 68.9"]);
    let cmd_a = format!("node-a={node_a}");
    let cmd_b = format!("node-b={node_b}");
    let power_out = run_with_flags(
        &temp,
        &server,
        "power-run",
        &wl,
        &[
            "--thermal-sensor-cmd",
            &cmd_a,
            "--thermal-sensor-cmd",
            &cmd_b,
            "--power-abort-w",
            "65",
            "--thermal-poll-interval-s",
            "0.05",
        ],
    );
    assert_eq!(power_out.status.code(), Some(4));
    let power_summary: Value = serde_json::from_slice(&power_out.stdout).unwrap();
    assert_eq!(power_summary["thermal"]["trip_reason"], "power_ceiling");
    assert_eq!(power_summary["thermal"]["trip"]["node"], "node-b");
    assert_eq!(
        power_summary["thermal"]["nodes"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn missing_and_hanging_sensors_obey_fail_closed_and_fail_open_policies() {
    let temp = Temp::new();
    let wl = workload(1, 0, 1);
    let wl_path = temp.path("sensor-err-wl.json");
    fs::write(&wl_path, serde_json::to_vec(&wl).unwrap()).unwrap();

    // Missing `nvidia-smi` (empty PATH) under fail-closed vs fail-open.
    let server_closed = Server::new(normal);
    let missing_closed = cli()
        .env("PATH", temp.path("no-bin"))
        .arg("run")
        .arg(&wl_path)
        .args([
            "--endpoint",
            &server_closed.endpoint,
            "--model",
            "fixture-model",
            "--local-http",
            "--json",
            "--thermal-guard",
            "--thermal-on-sensor-error",
            "fail-closed",
            "--out",
        ])
        .arg(temp.path("missing-closed"))
        .output()
        .unwrap();
    assert_eq!(missing_closed.status.code(), Some(4));
    assert_eq!(server_closed.count.load(Ordering::SeqCst), 0);
    let summary: Value = serde_json::from_slice(&missing_closed.stdout).unwrap();
    assert_eq!(summary["status"], "stopped-by-thermal-guard");
    assert_eq!(summary["thermal"]["tripped"], true);
    assert_eq!(summary["thermal"]["trip_reason"], "sensor_error");
    assert!(summary["thermal"]["sensor_errors"].as_u64().unwrap() >= 1);

    let server_open = Server::new(normal);
    let missing_open = cli()
        .env("PATH", temp.path("no-bin"))
        .arg("run")
        .arg(&wl_path)
        .args([
            "--endpoint",
            &server_open.endpoint,
            "--model",
            "fixture-model",
            "--local-http",
            "--json",
            "--thermal-guard",
            "--thermal-on-sensor-error",
            "fail-open",
            "--out",
        ])
        .arg(temp.path("missing-open"))
        .output()
        .unwrap();
    successful(&missing_open);
    assert_eq!(server_open.count.load(Ordering::SeqCst), 1);
    let summary: Value = serde_json::from_slice(&missing_open.stdout).unwrap();
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["thermal"]["tripped"], false);
    assert_eq!(summary["thermal"]["preflight"]["outcome"], "degraded");
    assert!(summary["thermal"]["sensor_errors"].as_u64().unwrap() >= 1);
    assert!(summary["thermal"]["last_sensor_error"].is_string());

    // Hanging sensor command (`sleep 30`) killed at `--thermal-sensor-timeout-s` under both policies.
    let server_hang_closed = Server::new(normal);
    let started = Instant::now();
    let hang_closed = run_with_flags(
        &temp,
        &server_hang_closed,
        "hang-closed",
        &wl,
        &[
            "--thermal-sensor-cmd",
            "sleep 30",
            "--thermal-sensor-timeout-s",
            "0.15",
            "--thermal-on-sensor-error",
            "fail-closed",
        ],
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(hang_closed.status.code(), Some(4));
    assert_eq!(server_hang_closed.count.load(Ordering::SeqCst), 0);
    let summary: Value = serde_json::from_slice(&hang_closed.stdout).unwrap();
    assert_eq!(summary["thermal"]["trip_reason"], "sensor_error");
    assert!(
        summary["thermal"]["last_sensor_error"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );

    let server_hang_open = Server::new(normal);
    let started = Instant::now();
    let hang_open = run_with_flags(
        &temp,
        &server_hang_open,
        "hang-open",
        &wl,
        &[
            "--thermal-sensor-cmd",
            "sleep 30",
            "--thermal-sensor-timeout-s",
            "0.15",
            "--thermal-poll-interval-s",
            "0.05",
            "--thermal-on-sensor-error",
            "fail-open",
        ],
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    successful(&hang_open);
    assert_eq!(server_hang_open.count.load(Ordering::SeqCst), 1);
    let summary: Value = serde_json::from_slice(&hang_open.stdout).unwrap();
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["thermal"]["tripped"], false);
    assert!(
        summary["thermal"]["last_sensor_error"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
}

#[test]
fn baseline_command_exits_four_and_preserves_receipt_when_thermal_guard_blocks() {
    let temp = Temp::new();
    let server = Server::new(normal);
    let dep = temp.path("dep.json");
    fs::write(&dep, serde_json::to_vec(&deployment()).unwrap()).unwrap();
    let hot = scripted_sensor(&temp, "baseline-hot", &["81, 50"]);
    let out = temp.path("baseline-blocked");
    let output = cli()
        .args([
            "baseline",
            "--endpoint",
            &server.endpoint,
            "--model",
            "fixture-model",
            "--local-http",
            "--client-placement",
            "same-host",
            "--workload",
            "portable-v1",
            "--thermal-sensor-cmd",
            &hot,
            "--thermal-cooldown-timeout-s",
            "0",
            "--json",
        ])
        .arg("--deployment")
        .arg(&dep)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(server.count.load(Ordering::SeqCst), 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["baseline_ready"], false);
    assert_eq!(report["stop_reason"], "stopped-by-thermal-guard");
    let acq = value(out.join("acquisition-00/run.json"));
    assert_eq!(acq["status"], "stopped-by-thermal-guard");
    assert_eq!(acq["thermal"]["tripped"], true);
    assert_eq!(acq["thermal"]["trip_reason"], "preflight_cooldown_timeout");
}

#[test]
fn scheduled_wave_and_human_output_cancel_cleanly_on_thermal_trip() {
    let temp = Temp::new();
    let server = Server::new(slow_streaming);
    let mut work = workload(1, 0, 1);
    work["version"] = json!(4);
    work["name"] = json!("thermal-schedule-fixture");
    work["limits"]["total_ms"] = json!(15_000);
    work["limits"]["idle_ms"] = json!(5_000);
    work["cases"] = json!([{"id":"a","messages":[{"role":"user","content":"A"}]}]);
    work["cells"] = json!([]);
    work["schedule"] = json!([{
        "id":"solo",
        "kind":"solo",
        "warmup_trials":0,
        "trials":1,
        "lanes":[{"id":"a","case":"a","arrival":{"kind":"fixed_offset","offset_us":0}}]
    }]);
    let wl_path = temp.path("sched-wl.json");
    fs::write(&wl_path, serde_json::to_vec(&work).unwrap()).unwrap();
    let sensor = scripted_sensor(&temp, "sched-spike", &["74, 42", "80, 52", "83.5, 68"]);
    let out_dir = temp.path("sched-run");
    let started = Instant::now();
    let output = cli()
        .arg("run")
        .arg(&wl_path)
        .args([
            "--endpoint",
            &server.endpoint,
            "--model",
            "fixture-model",
            "--local-http",
            "--thermal-sensor-cmd",
            &sensor,
            "--thermal-poll-interval-s",
            "0.05",
            "--out",
        ])
        .arg(&out_dir)
        .output()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(output.status.code(), Some(4));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("stopped-by-thermal-guard:"), "{text}");
    assert!(
        text.contains("Thermal guard TRIPPED (sensor-0): temperature_ceiling"),
        "{text}"
    );
    assert!(
        text.contains("Recovery: In-flight requests were cancelled"),
        "{text}"
    );
    let disk = value(out_dir.join("run.json"));
    assert_eq!(disk["status"], "stopped-by-thermal-guard");
    assert_eq!(disk["thermal"]["tripped"], true);
    assert_eq!(disk["thermal"]["trip_reason"], "temperature_ceiling");

    // A tampered run.json claiming `stopped-by-thermal-guard` without a tripped thermal receipt is rejected.
    let mut forged = disk;
    forged.as_object_mut().unwrap().remove("thermal");
    let forged_bytes = serde_json::to_vec_pretty(&forged).unwrap();
    fs::write(out_dir.join("run.json"), &forged_bytes).unwrap();
    fs::write(out_dir.join("session-000000/run.json"), &forged_bytes).unwrap();
    let rejected = cli()
        .args(["compare"])
        .arg(&out_dir)
        .arg(&out_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(1));
}
