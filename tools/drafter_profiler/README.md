# drafter-deep-profiler

Exact autopsy of a speculative-decoding drafter: why each draft token was rejected, and what each
fix is worth in tok/s on a measured verify-latency curve. A Rust CLI with no dependencies, fed by
small Python or Zig emitters. No model, GPU, or dataset is touched.

## Install and run

```sh
cd tools/drafter_profiler
make                 # build the Mac binary, run every check
make install         # ~/.local/bin/drafter-deep-profiler
make dist            # static Linux arm64 binary in dist/ (needs Zig 0.17)
```

The installed command is a small wrapper bound to the checkout it was installed from. It runs the
built binary, building it once on macOS.

```sh
drafter-deep-profiler profile  run.dprf --hw gb10_ink_0069a      # one drafter, plain text
drafter-deep-profiler profile  run.dprf --json                  # same, strict JSON
drafter-deep-profiler compare  a.dprf b.dprf                    # two drafters on the same rounds
drafter-deep-profiler whatif   run.dprf --hw all                # tok/s waterfall on every profile
drafter-deep-profiler validate run.dprf                         # wire checks and findings
drafter-deep-profiler schema                                  # DPRF v1 layout (also --json)
drafter-deep-profiler selftest                                # exact-math checks, 7/7 on a good build
```

`--curve FILE` prices with your own measurements: a TensorFold `profile.json`, or
`{"v_ms": [V(1), V(2), ...], "draft_ms": 1.8, "absorb_ms": 0.3}`. `--band` limits rounds to a
generated-position band (`prefix_0_47`, `body_48_255`, `tail_256p`); `--views` picks views.

## Trace in

`emitters/emit_trace.py` is the five-line drop-in for an eval harness (NumPy only):

```python
from emit_trace import TraceEmitter
em = TraceEmitter("run.dprf", model_id="target-model", drafter_id="drafter-v1")
em.prompt(0, token_ids, prompt_len=len(prompt_ids))            # optional
em.round(prompt_id=0, anchor_pos=282, target_tok=gold, draft_tok=draft,
         topk_ids=top_ids, topk_draft_logp=d_logp, topk_target_logp=t_logp)
em.close()
```

`round` takes one verified round; `target_tok` and `draft_tok` are required and everything else is
optional. Leave out what the harness cannot measure: the profiler reports that signal as absent
rather than reading a 0. `emitters/dprf_emit.zig` is the same writer for a Zig harness.
`python3 emitters/emit_trace.py IN OUT` converts between `.dprf`, `.npz`, `.jsonl.gz` and a
summary `.json`; the profiler reads `.dprf`.

| You have | Do this |
|---|---|
| per-slot captures (tokens, ranks, top-k, entropies) | `TraceEmitter`, or `.npz` / `.jsonl` arrays named like the `round` arguments, then `emit_trace.py` to `.dprf` |
| an existing summary (`k1`, `E7`) | `{"k1_pct": 63.07, "E7": 1.40625, "rounds": 352}` through `emit_trace.py`; the baseline and k = 1 match the quoted values only to within the rounding of whole rounds (the rebuilt k1 and E[L] are in the header's `drafter_id`), and every other row is labelled as a bound |

## What it answers

| View | Question |
|---|---|
| `rank_waterfall` | Where does the rejected token sit in the drafter's ranking (rank 2, 3-4, 5-8, ... beyond the shortlist)? R@k overall, at slot 0, in the body |
| `opt_tree` | Best 1..16-node trees under the fixed-length rank model, with chain and fanout diagnostics |
| `entropy_buckets` | Miss share and acceptance per entropy bucket, by target entropy or the drafter's when the target's is absent |
| `survival` | `P(accept_k \| accept_1..k-1)` per slot, and how many drafted rows each rejection throws away |
| `token_classes` | Which token classes miss (word starts, subwords, punctuation, whitespace, code) |
| `prompt_copy` | Share of misses whose target (with 0-3 tokens of context) already occurs in the prompt or prefix: the ceiling for copy and online-adaptation fixes |
| `shift_detector` | Does acceptance fall with generated position; do misses repeat within a prompt more than across prompts (the test-time-training gate) |
| `cascade_breaker` | What a perfect early-reject probe could save, with the recall needed to save 10% |
| `m3_sweep` | Sampled mode: draft temperature and top-p sweep under existing Block Verification, with paired trials and a separate slot-0 overlap on stored top-k support. No multi-slot GO from teacher-forced replay. |
| `whatif_hw` | Every counterfactual priced in tok/s on the chosen hardware profile |
| `vw_flamegraph` | The largest leak buckets: depth x entropy x class pair, in tok/s |
| `compare` | Paired delta with a prompt-clustered bootstrap CI, 2x2 disagreement, oracle union, and whether the other drafter's top-128 holds this drafter's misses |

Every what-if row carries a `status`: `measured` (straight from the trace), `exact` (computable
from what the trace measures), `oracle` (needs a predictor that is right in every round),
`if_fixed` (every miss in a leak bucket disappears), `simulated` (Monte-Carlo of the sampling law),
`limit` (a cost removed), or `lower_bound` / `upper_bound` when a rank is only known as a range or
the trace comes from a summary. A view with missing inputs prints `n/a` and why, never a number.

A varying or zero draft length selects which prefixes survive. `invalid_dynamic_k` excludes the
tree from `whatif`; static lengths exceeding the shortest draft give lower bounds. On fixed-length
traces, a child of an alternative prefix uses unobserved conditionals (`independence_upper_bound`,
an optimistic model, not a guaranteed bound). Check each budget's status, `is_chain` and `max_fanout`.
Leak values count each first reject once, plus the mean tail conditional on accepting its slot.
They are counterfactuals, not measured training gains.

## Hardware profiles

`gb10_ink_0069a`, `gb10_ink_brief`, `m5u_ink_live`, `m5u_ink_opt`, `gb10_q4_p678`, `m5u_q4`, plus
`--curve` for anything else. `selftest` checks the built-in curves against `pricing_model.py`.

Collect counters with `ncu --cache-control all`. Never subtract byte floors from
`ncu --set full --cache-control none`: replay can warm L2 between passes and mix warm counters
with cold timings. Measure live durations separately with hook-free
`nsys profile --cuda-graph-trace=node`, matching the decode kernels and row widths in use.

## Checks

`make` runs the Rust tests and `tests/cross_lang_parity.py`: the NumPy writer, the Zig writer and
`pack` must produce identical bytes; the emitter's `.dprf`, `.npz` and `.jsonl.gz` forms must
round-trip byte for byte; the OPT-Tree DP is compared with brute-force enumeration; Leviathan
acceptance equals `1 - TVD` whatever the record order; rank, entropy and class counts must sum to
the reached slots; reports must be strict JSON with no non-finite number; corrupt and hostile
inputs must only fail. `make bench` profiles a 99,995-slot trace in under 15 ms end to end.

## Limits

Ranks are exact only where the writer measured them. A miss without a rank or a shortlist flag gets
no tree price and makes recall a stated lower bound. Sampled-mode views need the drafter's top-k
tables (up to 128 records per slot); teacher-forced capture is needed for the recycle rate.
