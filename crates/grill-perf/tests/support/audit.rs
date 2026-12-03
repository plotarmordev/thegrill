use super::*;

const HIGHER: &str = "higher_is_better";
const LOWER: &str = "lower_is_better";

/// Fixed-seed LCG so every fixture is reproducible; yields values in [-1, 1].
fn noise(count: usize, seed: u64) -> Vec<f64> {
    let mut state = seed;
    (0..count)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        })
        .collect()
}

fn hashes(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("{index:064x}")).collect()
}

fn receipt(direction: &str, values: &[f64], hashes: Option<&[String]>, peak: Option<u64>) -> Value {
    let cells: Vec<Value> = values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let mut cell = json!({"id": format!("prompt-{index:03}"), "value": value});
            if let Some(hash) = hashes.and_then(|all| all.get(index)) {
                cell["output_sha256"] = json!(hash);
            }
            cell
        })
        .collect();
    let mut receipt = json!({
        "version": 1,
        "kind": "aba2-audit-receipt-v1",
        "metric": "tokens_per_second",
        "direction": direction,
        "cells": cells,
    });
    if let Some(peak) = peak {
        receipt["peak_memory_bytes"] = json!(peak);
    }
    receipt
}

fn audit(temp: &Temp, receipts: [&Value; 3], args: &[&str]) -> Output {
    let mut command = cli();
    command.arg("audit");
    for (name, receipt) in ["a1.json", "b.json", "a2.json"].into_iter().zip(receipts) {
        fs::write(temp.path(name), serde_json::to_vec(receipt).unwrap()).unwrap();
        command.arg(temp.path(name));
    }
    command.args(args).output().unwrap()
}

/// Runs with `--json` and checks the exit code agrees with the verdict.
fn report(receipts: [&Value; 3], args: &[&str], exit: i32) -> Value {
    let temp = Temp::new();
    let mut all = args.to_vec();
    all.push("--json");
    let output = audit(&temp, receipts, &all);
    assert_eq!(
        output.status.code(),
        Some(exit),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn rejected(receipts: [&Value; 3], args: &[&str]) {
    let temp = Temp::new();
    let output = audit(&temp, receipts, args);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(output.stderr.starts_with(b"grill-perf: "));
}

/// A1 near 100 with spread, A2 within 0.1% of A1, B scaled by `factor` with 0.2% noise.
fn shape(cells: usize, factor: f64) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let spread = noise(cells, 1);
    let drift = noise(cells, 2);
    let jitter = noise(cells, 3);
    let a1: Vec<f64> = spread.iter().map(|n| 100.0 + 2.0 * n).collect();
    let a2 = a1
        .iter()
        .zip(&drift)
        .map(|(v, n)| v * (1.0 + 0.001 * n))
        .collect();
    let b = a1
        .iter()
        .zip(&jitter)
        .map(|(v, n)| v * factor * (1.0 + 0.002 * n))
        .collect();
    (a1, b, a2)
}

fn status<'a>(report: &'a Value, section: &str) -> &'a str {
    report[section]["status"].as_str().unwrap()
}

#[test]
fn audit_clear_win_promotes_with_parity_and_memory_inside_budget() {
    let (a1, b, a2) = shape(256, 1.05);
    let all = hashes(256);
    let report = report(
        [
            &receipt(HIGHER, &a1, Some(&all), Some(20_000_000_000)),
            &receipt(HIGHER, &b, Some(&all), Some(20_100_000_000)),
            &receipt(HIGHER, &a2, Some(&all), Some(20_000_000_000)),
        ],
        &["--max-mem-delta-gb", "0.5"],
        0,
    );
    assert_eq!(report["verdict"], "PROMOTE");
    assert_eq!(status(&report, "effect"), "GAIN");
    assert_eq!(status(&report, "drift"), "DRIFT_OK");
    assert_eq!(status(&report, "parity"), "PARITY_PASS");
    assert_eq!(report["parity"]["matched"], 256);
    assert_eq!(report["parity"]["total"], 256);
    assert_eq!(status(&report, "memory"), "MEM_PASS");
    let interval = &report["effect"]["gain_interval_percent"];
    assert!(interval[0].as_f64().unwrap() > 4.0);
    assert!(interval[1].as_f64().unwrap() < 6.0);
}

#[test]
fn audit_drift_larger_than_the_gain_holds_even_when_b_beats_both_baselines() {
    let report_one = report(
        [
            &receipt(HIGHER, &[100.0], None, None),
            &receipt(HIGHER, &[103.0], None, None),
            &receipt(HIGHER, &[95.0], None, None),
        ],
        &[],
        2,
    );
    assert_eq!(report_one["verdict"], "HOLD_NOISY");
    assert_eq!(status(&report_one, "drift"), "DRIFT_FAIL");

    let a1: Vec<f64> = noise(32, 4).iter().map(|n| 100.0 + n).collect();
    let b: Vec<f64> = a1.iter().map(|v| v * 1.03).collect();
    let a2: Vec<f64> = a1.iter().map(|v| v * 0.95).collect();
    let report = report(
        [
            &receipt(HIGHER, &a1, None, None),
            &receipt(HIGHER, &b, None, None),
            &receipt(HIGHER, &a2, None, None),
        ],
        &[],
        2,
    );
    assert_eq!(report["verdict"], "HOLD_NOISY");
    assert_eq!(status(&report, "drift"), "DRIFT_FAIL");
    assert!(
        report["effect"]["gain_against_a1_percent"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert!(
        report["effect"]["gain_against_a2_percent"]
            .as_f64()
            .unwrap()
            > 0.0
    );
}

#[test]
fn audit_single_output_mismatch_rejects_a_speed_win() {
    let (a1, b, a2) = shape(256, 1.05);
    let all = hashes(256);
    let mut changed = all.clone();
    changed[128] = "f".repeat(64);
    let report = report(
        [
            &receipt(HIGHER, &a1, Some(&all), None),
            &receipt(HIGHER, &b, Some(&changed), None),
            &receipt(HIGHER, &a2, Some(&all), None),
        ],
        &[],
        2,
    );
    assert_eq!(report["verdict"], "REJECT_PARITY");
    assert_eq!(status(&report, "parity"), "PARITY_FAIL");
    assert_eq!(report["parity"]["matched"], 255);
    assert_eq!(report["parity"]["compared"], 256);
    assert_eq!(report["parity"]["first_mismatch"]["index"], 128);
    assert_eq!(report["parity"]["first_mismatch"]["cell"], "prompt-128");
}

#[test]
fn audit_underpowered_noise_is_inconclusive() {
    let a1: Vec<f64> = noise(40, 5).iter().map(|n| 100.0 + n).collect();
    let b: Vec<f64> = a1
        .iter()
        .zip(noise(40, 6))
        .map(|(v, n)| v * (1.002 + 0.05 * n))
        .collect();
    let report = report(
        [
            &receipt(HIGHER, &a1, None, None),
            &receipt(HIGHER, &b, None, None),
            &receipt(HIGHER, &a1, None, None),
        ],
        &[],
        2,
    );
    assert_eq!(report["verdict"], "HOLD_NOISY");
    assert_eq!(status(&report, "effect"), "INCONCLUSIVE");
    let interval = &report["effect"]["gain_interval_percent"];
    assert!(interval[0].as_f64().unwrap() < 0.0);
    assert!(interval[1].as_f64().unwrap() > 0.0);
}

#[test]
fn audit_missing_optional_evidence_promotes_unless_it_is_required() {
    let (a1, b, a2) = shape(64, 1.05);
    let receipts = [
        receipt(HIGHER, &a1, None, None),
        receipt(HIGHER, &b, None, None),
        receipt(HIGHER, &a2, None, None),
    ];
    let [first, second, third] = &receipts;
    let report_open = report([first, second, third], &[], 0);
    assert_eq!(report_open["verdict"], "PROMOTE");
    assert_eq!(status(&report_open, "parity"), "PARITY_UNAVAILABLE");
    assert_eq!(status(&report_open, "memory"), "MEM_UNAVAILABLE");
    let required = report([first, second, third], &["--require-parity"], 2);
    assert_eq!(required["verdict"], "HOLD_NOISY");
    let budgeted = report([first, second, third], &["--max-mem-delta-gb", "1"], 2);
    assert_eq!(budgeted["verdict"], "HOLD_NOISY");
}

fn finite_numbers(value: &Value) {
    match value {
        Value::Null => panic!("null where a number is expected"),
        Value::Number(number) => assert!(number.as_f64().unwrap().is_finite()),
        Value::Array(items) => items.iter().for_each(finite_numbers),
        Value::Object(fields) => fields.values().for_each(finite_numbers),
        Value::Bool(_) | Value::String(_) => {}
    }
}

#[test]
fn audit_zero_variance_inputs_stay_finite_and_exact() {
    let flat = [100.0; 8];
    let report_win = report(
        [
            &receipt(HIGHER, &flat, None, None),
            &receipt(HIGHER, &[105.0; 8], None, None),
            &receipt(HIGHER, &flat, None, None),
        ],
        &[],
        0,
    );
    assert_eq!(report_win["verdict"], "PROMOTE");
    let interval = &report_win["effect"]["gain_interval_percent"];
    assert!((interval[0].as_f64().unwrap() - 5.0).abs() < 1e-9);
    assert!((interval[1].as_f64().unwrap() - 5.0).abs() < 1e-9);
    let p = report_win["effect"]["signed_rank_p"].as_f64().unwrap();
    assert!((p - 2.0 / 256.0).abs() < 1e-12);

    let report_tie = report(
        [
            &receipt(HIGHER, &flat, None, None),
            &receipt(HIGHER, &flat, None, None),
            &receipt(HIGHER, &flat, None, None),
        ],
        &[],
        2,
    );
    assert_eq!(report_tie["verdict"], "HOLD_NOISY");
    assert_eq!(status(&report_tie, "effect"), "INCONCLUSIVE");
    assert_eq!(report_tie["effect"]["cells_tied"], 8);
    assert_eq!(report_tie["effect"]["signed_rank_p"].as_f64(), Some(1.0));
    finite_numbers(&report_tie["effect"]);
    finite_numbers(&report_tie["drift"]);
}

#[test]
fn audit_needs_enough_moved_cells_to_promote() {
    let single = report(
        [
            &receipt(HIGHER, &[100.0], None, None),
            &receipt(HIGHER, &[105.0], None, None),
            &receipt(HIGHER, &[100.0], None, None),
        ],
        &[],
        2,
    );
    assert_eq!(single["verdict"], "HOLD_NOISY");
    let (a1, b, a2) = shape(8, 1.05);
    let eight = report(
        [
            &receipt(HIGHER, &a1, None, None),
            &receipt(HIGHER, &b, None, None),
            &receipt(HIGHER, &a2, None, None),
        ],
        &[],
        0,
    );
    assert_eq!(eight["verdict"], "PROMOTE");
}

#[test]
fn audit_regressions_and_memory_overruns_are_rejected() {
    let (a1, b, a2) = shape(64, 0.95);
    let slower = report(
        [
            &receipt(HIGHER, &a1, None, None),
            &receipt(HIGHER, &b, None, None),
            &receipt(HIGHER, &a2, None, None),
        ],
        &[],
        2,
    );
    assert_eq!(slower["verdict"], "REJECT_REGRESSION");
    assert_eq!(status(&slower, "effect"), "REGRESSION");

    let (a1, b, a2) = shape(64, 1.05);
    let receipts = [
        receipt(HIGHER, &a1, None, Some(20_000_000_000)),
        receipt(HIGHER, &b, None, Some(21_200_000_000)),
        receipt(HIGHER, &a2, None, Some(20_000_000_000)),
    ];
    let [first, second, third] = &receipts;
    let budget = ["--max-mem-delta-gb", "0.5"];
    let heavy = report([first, second, third], &budget, 2);
    assert_eq!(heavy["verdict"], "REJECT_REGRESSION");
    assert_eq!(status(&heavy, "memory"), "MEM_FAIL");
    assert_eq!(heavy["memory"]["delta_bytes"], 1_200_000_000);

    let temp = Temp::new();
    let output = audit(&temp, [first, second, third], &budget);
    assert_eq!(output.status.code(), Some(2));
    let markdown = String::from_utf8(output.stdout).unwrap();
    assert!(markdown.contains("GB"));
    assert!(!markdown.contains("GiB"));
    assert!(!markdown.contains("MiB"));
}

#[test]
fn audit_lower_is_better_counts_a_drop_as_a_gain() {
    let (a1, b, a2) = shape(64, 0.95);
    let report = report(
        [
            &receipt(LOWER, &a1, None, None),
            &receipt(LOWER, &b, None, None),
            &receipt(LOWER, &a2, None, None),
        ],
        &[],
        0,
    );
    assert_eq!(report["verdict"], "PROMOTE");
    assert!(report["effect"]["gain_percent"].as_f64().unwrap() > 0.0);
    assert!(report["effect"]["change_percent"]["mean"].as_f64().unwrap() < 0.0);
}

#[test]
fn audit_baseline_and_partial_parity_hold() {
    let (a1, b, a2) = shape(64, 1.05);
    let all = hashes(64);
    let mut drifted = all.clone();
    drifted[10] = "e".repeat(64);
    let baseline = report(
        [
            &receipt(HIGHER, &a1, Some(&all), None),
            &receipt(HIGHER, &b, Some(&all), None),
            &receipt(HIGHER, &a2, Some(&drifted), None),
        ],
        &[],
        2,
    );
    assert_eq!(baseline["verdict"], "HOLD_NOISY");
    assert_eq!(status(&baseline, "parity"), "BASELINE_PARITY_FAIL");

    let partial = report(
        [
            &receipt(HIGHER, &a1, Some(&all), None),
            &receipt(HIGHER, &b, Some(&all[..32]), None),
            &receipt(HIGHER, &a2, Some(&all), None),
        ],
        &[],
        2,
    );
    assert_eq!(partial["verdict"], "HOLD_NOISY");
    assert_eq!(status(&partial, "parity"), "PARITY_PARTIAL");
}

#[test]
fn audit_rejects_invalid_receipts_and_thresholds() {
    let values = [100.0, 101.0, 102.0];
    let good = receipt(HIGHER, &values, None, None);

    let mut renamed = good.clone();
    renamed["cells"][1]["id"] = json!("prompt-999");
    rejected([&good, &renamed, &good], &[]);

    let mut unknown = good.clone();
    unknown["extra"] = json!(true);
    rejected([&good, &unknown, &good], &[]);

    let mut zero = good.clone();
    zero["cells"][0]["value"] = json!(0.0);
    rejected([&good, &zero, &good], &[]);

    for hash in ["A".repeat(64), "a".repeat(63)] {
        let mut bad = good.clone();
        bad["cells"][0]["output_sha256"] = json!(hash);
        rejected([&good, &bad, &good], &[]);
    }

    let mut duplicate = good.clone();
    duplicate["cells"][1]["id"] = json!("prompt-000");
    rejected([&duplicate, &duplicate, &duplicate], &[]);

    let mut kind = good.clone();
    kind["kind"] = json!("aba2-audit-receipt-v2");
    rejected([&good, &kind, &good], &[]);

    rejected(
        [&good, &good, &good],
        &["--drift-warn-percent", "5", "--drift-fail-percent", "1"],
    );
}

#[test]
fn audit_missing_or_partial_a2_hashes_never_promote() {
    let (a1, b, a2) = shape(12, 1.08);
    let all = hashes(12);
    let r_a1 = receipt(HIGHER, &a1, Some(&all), None);
    let r_b = receipt(HIGHER, &b, Some(&all), None);
    let r_a2_full = receipt(HIGHER, &a2, Some(&all), None);

    let full = report([&r_a1, &r_b, &r_a2_full], &["--require-parity"], 0);
    assert_eq!(full["verdict"], "PROMOTE");
    assert_eq!(status(&full, "parity"), "PARITY_PASS");
    assert_eq!(full["parity"]["total"], 12);
    assert_eq!(full["parity"]["compared"], 12);
    assert_eq!(full["parity"]["matched"], 12);
    assert_eq!(full["parity"]["baseline_compared"], 12);
    assert_eq!(full["parity"]["baseline_matched"], 12);

    let r_a2_omitted = receipt(HIGHER, &a2, None, None);
    let mut r_a2_all_null = r_a2_full.clone();
    for cell in r_a2_all_null["cells"].as_array_mut().unwrap() {
        cell["output_sha256"] = Value::Null;
    }
    let r_a2_eleven = receipt(HIGHER, &a2, Some(&all[..11]), None);
    let mut r_a2_one_null = r_a2_full.clone();
    r_a2_one_null["cells"][11]["output_sha256"] = Value::Null;

    for (a2_case, expected_baseline) in [
        (&r_a2_omitted, 0),
        (&r_a2_all_null, 0),
        (&r_a2_eleven, 11),
        (&r_a2_one_null, 11),
    ] {
        for args in [&[][..], &["--require-parity"][..]] {
            let held = report([&r_a1, &r_b, a2_case], args, 2);
            assert_eq!(held["verdict"], "HOLD_NOISY");
            assert_eq!(status(&held, "parity"), "PARITY_PARTIAL");
            assert_eq!(held["parity"]["total"], 12);
            assert_eq!(held["parity"]["compared"], 12);
            assert_eq!(held["parity"]["matched"], 12);
            assert_eq!(held["parity"]["baseline_compared"], expected_baseline);
            assert_eq!(held["parity"]["baseline_matched"], expected_baseline);
        }
    }
}

#[test]
fn audit_missing_a1_or_b_hashes_and_empty_digests_fail_closed() {
    let (a1, b, a2) = shape(12, 1.08);
    let all = hashes(12);
    let r_a1 = receipt(HIGHER, &a1, Some(&all), None);
    let r_b = receipt(HIGHER, &b, Some(&all), None);
    let r_a2 = receipt(HIGHER, &a2, Some(&all), None);

    // Missing A1 hashes (omitted or explicit null) hold when parity is required.
    let r_a1_omitted = receipt(HIGHER, &a1, None, None);
    let mut r_a1_null = r_a1.clone();
    for cell in r_a1_null["cells"].as_array_mut().unwrap() {
        cell["output_sha256"] = Value::Null;
    }
    for a1_case in [&r_a1_omitted, &r_a1_null] {
        let held = report([a1_case, &r_b, &r_a2], &["--require-parity"], 2);
        assert_eq!(held["verdict"], "HOLD_NOISY");
        assert_eq!(status(&held, "parity"), "PARITY_UNAVAILABLE");
        assert_eq!(held["parity"]["compared"], 0);
        assert_eq!(held["parity"]["baseline_compared"], 0);
    }

    // Missing B hashes (omitted or explicit null) hold in both modes when A1 and A2 are hashed.
    let r_b_omitted = receipt(HIGHER, &b, None, None);
    let mut r_b_null = r_b.clone();
    for cell in r_b_null["cells"].as_array_mut().unwrap() {
        cell["output_sha256"] = Value::Null;
    }
    for b_case in [&r_b_omitted, &r_b_null] {
        for args in [&[][..], &["--require-parity"][..]] {
            let held = report([&r_a1, b_case, &r_a2], args, 2);
            assert_eq!(held["verdict"], "HOLD_NOISY");
            assert_eq!(status(&held, "parity"), "PARITY_PARTIAL");
            assert_eq!(held["parity"]["compared"], 0);
            assert_eq!(held["parity"]["baseline_compared"], 12);
            assert_eq!(held["parity"]["baseline_matched"], 12);
        }
    }

    // Empty string output_sha256 is rejected at receipt admission.
    let mut r_a2_empty_str = r_a2.clone();
    r_a2_empty_str["cells"][0]["output_sha256"] = json!("");
    rejected([&r_a1, &r_b, &r_a2_empty_str], &["--require-parity"]);

    // When both B and A2 disagree with A1, REJECT_PARITY wins and reports both mismatches.
    let mut bad_b = all.clone();
    bad_b[2] = "d".repeat(64);
    let mut bad_a2 = all.clone();
    bad_a2[9] = "e".repeat(64);
    let both = report(
        [
            &r_a1,
            &receipt(HIGHER, &b, Some(&bad_b), None),
            &receipt(HIGHER, &a2, Some(&bad_a2), None),
        ],
        &["--require-parity"],
        2,
    );
    assert_eq!(both["verdict"], "REJECT_PARITY");
    assert_eq!(status(&both, "parity"), "PARITY_FAIL");
    assert_eq!(both["parity"]["first_mismatch"]["index"], 2);
    assert_eq!(both["parity"]["baseline_first_mismatch"]["index"], 9);
}

#[test]
fn audit_output_is_byte_identical_across_runs() {
    let (a1, b, a2) = shape(128, 1.02);
    let receipts = [
        receipt(HIGHER, &a1, None, None),
        receipt(HIGHER, &b, None, None),
        receipt(HIGHER, &a2, None, None),
    ];
    let [first, second, third] = &receipts;
    let temp = Temp::new();
    for args in [&["--json"][..], &[][..]] {
        let outputs: Vec<Vec<u8>> = (0..2)
            .map(|_| audit(&temp, [first, second, third], args).stdout)
            .collect();
        assert!(!outputs[0].is_empty());
        assert_eq!(outputs[0], outputs[1]);
    }
}
