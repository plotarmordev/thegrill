# A/B/A2 promotion audit

`grill-perf audit A1 B A2` reads three per-cell results offline and gives one
promotion verdict for candidate B against the baseline measured before (A1) and
after (A2) it. It is deterministic: the same inputs give the same report.

It is not verified execution: receipt values, hashes and memory are declared by
whoever wrote them. It is not causal attribution: a verdict says B differed from
both baseline runs, not why.

## Command

```sh
grill-perf audit A1 B A2 [options]
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--drift-warn-percent F` | 1.5 | drift warning threshold |
| `--drift-fail-percent F` | 3.0 | drift failure threshold |
| `--max-mem-delta-gb F` | off | peak-memory budget in decimal GB |
| `--require-parity` | off | hold unless every cell is hashed on A1, B and A2 |
| `--json` | off | JSON report instead of Markdown |

| Exit | Meaning |
| --- | --- |
| 0 | PROMOTE |
| 2 | HOLD_NOISY or REJECT_* |
| 1 | invalid input; stderr starts `grill-perf: `, stdout empty |

```sh
grill-perf audit a1.json b.json a2.json --max-mem-delta-gb 0.5 --require-parity
grill-perf audit results/a results/b results/a2 --json
```

## Receipts

A file argument is an `aba2-audit-receipt-v1` receipt. Unknown fields are
rejected.

```json
{
  "version": 1,
  "kind": "aba2-audit-receipt-v1",
  "metric": "tokens_per_second",
  "direction": "higher_is_better",
  "peak_memory_bytes": 21000000000,
  "cells": [
    {"id": "prompt-0", "value": 41.2, "output_sha256": "<64 lowercase hex>"},
    {"id": "prompt-1", "value": 39.8},
    {"id": "prompt-2", "value": 40.5}
  ]
}
```

- `direction` is `higher_is_better` or `lower_is_better`.
- `metric` and cell `id` are 1 to 128 bytes of ASCII letters, digits or `._-:/`.
- 1 to 16,384 cells with unique ids; each `value` is a positive finite number.
- `peak_memory_bytes` and `output_sha256` are optional.
- All three inputs share metric, direction and the same ordered cell ids.

A directory argument is a verified thegrill capture root. Its 8 acquisition
medians become cells `acquisition-00` to `acquisition-07`, metric
`median_achieved_completion_tokens_per_second`, higher is better, with no
hashes and no memory.

## Statistics

- Baseline per cell = mean of A1 and A2.
- Change of mean, median, p95, p99 and geomean of B against the baseline, in
  percent. Gain is signed so that positive is better; for `lower_is_better` it
  is the negated change.
- Paired bootstrap: 10,000 whole-cell resamples, fixed seed 20261202 with
  SplitMix64; percentile 95% interval of the pooled gain.
- Exact two-sided binomial sign test over moved (non-tied) cells.
- Wilcoxon signed-rank, two-sided: exact null distribution up to 256 moved
  cells, above that a normal approximation with tie-corrected variance and
  continuity correction.
- Quantiles use type-7 linear interpolation.

Effect is `GAIN` when signed-rank p <= 0.05, the interval's low end is above 0,
and the gain is positive against A1 and against A2 separately. `REGRESSION` is
the mirror. Otherwise `INCONCLUSIVE`.

## Drift guard

Signed mean, median and p95 drift of A2 against A1. The gating value is the
larger magnitude of mean and median drift.

| Status | When |
| --- | --- |
| DRIFT_OK | at or below the warn threshold |
| DRIFT_WARN | above warn, at or below fail |
| DRIFT_FAIL | above fail, or above half of the absolute gain |

## Parity gate

Compares `output_sha256` of B and of A2 against A1, only for cells hashed on
both sides. The first matching row applies.

| Status | Meaning |
| --- | --- |
| PARITY_FAIL | a B hash differs from A1 |
| BASELINE_PARITY_FAIL | an A2 hash differs from A1 |
| PARITY_PASS | every cell hashed on A1, B and A2, all matched |
| PARITY_UNAVAILABLE | no cell hashed on both A1 and B, and none on both A1 and A2 |
| PARITY_PARTIAL | some cells hashed on A1/B or A1/A2 without full three-arm coverage, all matched |

## Memory gate

Peaks are bytes from the receipts. The baseline is the smaller of the A1 and
A2 peaks present; delta = B peak minus baseline. The budget is decimal GB
(10^9 bytes); displays use decimal GB/MB only.

| Status | Meaning |
| --- | --- |
| MEM_UNAVAILABLE | B peak, or both baseline peaks, missing |
| MEM_NOT_GATED | peaks present, no budget given |
| MEM_FAIL | delta above budget |
| MEM_PASS | delta within budget |

## Verdict

First matching row wins.

| Condition | Verdict |
| --- | --- |
| PARITY_FAIL | REJECT_PARITY |
| MEM_FAIL | REJECT_REGRESSION |
| DRIFT_FAIL, BASELINE_PARITY_FAIL, PARITY_PARTIAL, PARITY_UNAVAILABLE with `--require-parity`, or MEM_UNAVAILABLE with `--max-mem-delta-gb` | HOLD_NOISY |
| GAIN | PROMOTE |
| REGRESSION | REJECT_REGRESSION |
| INCONCLUSIVE | HOLD_NOISY |

## Limits

- Cells are assumed independent and exchangeable.
- Fewer than 6 moved cells can never be decisive.
- Drift inside the B period is not observable.
- Values derived through ln/exp, such as geomean, may differ in the last digit
  across platforms; verdicts do not depend on them.
