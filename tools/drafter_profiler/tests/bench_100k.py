"""Benchmark gate: profile a synthetic 100,000-slot core trace (6.86 MB) in under 15 ms.
Run: python3 tests/bench_100k.py [PATH-TO-BINARY]. The second number adds 256 prompt token
sequences (76,800 tokens) for the suffix-automaton pass and is reported, not gated."""
from __future__ import annotations

import os
import statistics
import sys
import tempfile
import time
from pathlib import Path

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "emitters"))
from dprf_emit import ROUND_DT, SLOT_DT, SPAN_DT, write_dprf  # noqa: E402

BIN = Path(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("DDP", ROOT / "target/release/drafter-deep-profiler"))
(ROUNDS, K, PROMPTS, LIMIT_MS) = (14_285, 7, 256, 15.0)


def core(rounds: np.ndarray, slots: np.ndarray) -> None:
    rng = np.random.default_rng(20261208)
    hit = rng.random((ROUNDS, K)) < 0.6
    on_path = np.logical_and.accumulate(hit, axis=1)
    ka = on_path.sum(axis=1)
    first_reject = on_path & ~hit
    for i in range(ROUNDS):
        rounds[i] = (i % PROMPTS, 200 + 3 * i, 0, K, ka[i], 0, 0, 0, 0, 200)
    s = slots.reshape(ROUNDS, K)
    acc = on_path & hit
    s["draft_tok"] = np.where(acc, 7, 8)
    s["target_tok"] = 7
    s["draft_rank_of_target"] = np.where(acc, 1, np.where(first_reject, rng.integers(2, 65, (ROUNDS, K)), 0))
    s["slot_idx"] = np.arange(K)
    s["parent_slot"] = np.arange(K) - 1
    s["slot_flags"] = acc.astype(np.uint8) | (first_reject.astype(np.uint8) << 1) | ((~on_path).astype(np.uint8) << 2)
    for i in range(ROUNDS):
        s["round_idx"][i * K:(i + 1) * K] = i

def spawn(args: list[str]) -> None:
    """Runs to completion with output discarded. posix_spawn keeps the harness cost near 1 ms,
    where `subprocess.run` adds about 8 ms on this host and would hide the real number."""
    null = os.open(os.devnull, os.O_WRONLY)
    pid = os.posix_spawn(args[0], args, os.environ, file_actions=[(os.POSIX_SPAWN_DUP2, null, 1), (os.POSIX_SPAWN_DUP2, null, 2)])
    os.close(null)
    _, status = os.waitpid(pid, 0)
    assert status == 0, f"{args} exited with {status}"


def timed(args: list[str], runs: int = 30) -> list[float]:
    for _ in range(5):
        spawn(args)
    out = []
    for _ in range(runs):
        t0 = time.perf_counter()
        spawn(args)
        out.append((time.perf_counter() - t0) * 1000.0)
    return out


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="dprf-bench-") as tmp:
        (rounds, slots) = (np.zeros(ROUNDS, ROUND_DT), np.zeros(ROUNDS * K, SLOT_DT))
        core(rounds, slots)
        plain = Path(tmp) / "core.dprf"
        size = write_dprf(plain, rounds, slots, model_id="synth-100k", drafter_id="synth-100k", vocab_size=9)
        assert size == (192 + ROUNDS * 32 + 63) // 64 * 64 + ROUNDS * K * 64, size
        floor = statistics.median(timed(["/usr/bin/true"]))
        ms = [x - floor for x in timed([str(BIN), "profile", str(plain), "--json"])]
        median = statistics.median(ms)
        print(f"profile {ROUNDS * K:,} slots ({size / 1e6:.2f} MB), 30 runs after 5 warm-ups, spawn floor {floor:.2f} ms removed: min {min(ms):.2f} ms, median {median:.2f} ms, max {max(ms):.2f} ms")
        # informational: the same trace plus periodic prompt sequences for the suffix automaton
        ids = np.arange(300 * PROMPTS).reshape(PROMPTS, 300) % 97 + 1
        for i in range(ROUNDS):
            rounds["anchor_pos"][i] = 199 + (3 * i) % 93
            slots["target_tok"][i * K:(i + 1) * K] = ids[i % PROMPTS, 200 + (3 * i) % 93:200 + (3 * i) % 93 + K]
        spans = np.zeros(PROMPTS, SPAN_DT)
        spans["prompt_id"], spans["tok_offset"], spans["prompt_len"], spans["total_len"] = np.arange(PROMPTS), np.arange(PROMPTS) * 300, 200, 300
        copy = Path(tmp) / "copy.dprf"
        write_dprf(copy, rounds, slots, topk=None, spans=spans, prompt_toks=ids.ravel(), model_id="synth-100k", drafter_id="synth-100k", vocab_size=1000)
        ms2 = [x - floor for x in timed([str(BIN), "profile", str(copy), "--json"], 15)]
        print(f"same trace + {PROMPTS} prompt sequences ({PROMPTS * 300:,} tokens): median {statistics.median(ms2):.2f} ms")
        ok = median < LIMIT_MS
        print(f"bench_100k: {'ok' if ok else 'FAIL'} (median {median:.2f} ms, limit {LIMIT_MS:.0f} ms, {BIN})")
        return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
