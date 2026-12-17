"""Cross-language parity: the NumPy emitter, the Zig 0.17.0 live stream and the Rust reader must
agree byte for byte. Run: python3 tests/cross_lang_parity.py [PATH-TO-BINARY] (env ZIG overrides zig)."""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "emitters"))
from dprf_emit import ROUND_DT, SLOT_DT, TOPK_DT, read_dprf, read_header, write_dprf  # noqa: E402

BIN = Path(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("DDP", ROOT / "target/release/drafter-deep-profiler"))
ZIG = os.environ.get("ZIG", "zig")
KA = [1, 2, 3, 0, 2, 1]


def synthetic(width: int):
    """The same arithmetic fixture as `demo()` in emitters/dprf_emit.zig."""
    rounds, slots, topk = np.zeros(6, ROUND_DT), np.zeros(18, SLOT_DT), np.zeros((18, width), TOPK_DT)
    f = np.float64
    for i in range(6):
        rounds[i] = (i % 3, 40 + 7 * i, 0, 3, KA[i], 0, 0, 0, 0, 40)
        for j in range(3):
            draft = (i * 7 + j * 13) % 2000
            hit = j < KA[i]
            target = draft if hit else draft + 1 + j
            s = slots[3 * i + j]
            s["round_idx"], s["draft_tok"], s["target_tok"] = i, draft, target
            s["target_rank_of_draft"], s["draft_rank_of_target"] = (1, 1) if hit else (2 + j, 5 + j)
            s["p_target_tok"], s["p_draft_tok"], s["q_draft_tok"], s["q_target_tok"] = f(0.5 - 0.05 * j), f(0.3 + 0.01 * i), 0.25, 0.2
            s["entropy_target"], s["entropy_draft"], s["tvd_exact"] = f(0.4 + 0.1 * j), 0.6, 0.1
            s["mid_reject_logit"] = s["gumbel_margin"] = np.nan  # absent signals stay NaN, never 0
            s["slot_idx"], s["parent_slot"] = j, j - 1
            s["slot_flags"] = (1 if hit else 0) | (2 if j == KA[i] else 0) | (4 if j > KA[i] else 0)
            s["tok_class_pair"] = ((target % 7 + 1) << 4) | (draft % 7 + 1)
            for c in range(width):
                topk[3 * i + j, c] = ((draft + 3 * c) % 2000, f(-0.1 * (c + 1)), f(-0.2 * (c + 1)))
    return rounds, slots, topk


def run(*args: str) -> str:
    return subprocess.run([str(BIN), *args], check=True, capture_output=True, text=True).stdout


def emitter(d: Path) -> None:
    """The five-line emitter, its three file forms, the flat NPZ and summary converters."""
    from emit_trace import TraceEmitter, convert

    rng = np.random.default_rng(7)
    ka = [int(x) for x in rng.integers(0, 8, 60)]
    em = TraceEmitter(str(d / "em.dprf"), model_id="inkling-2-mini", drafter_id="emitter-check")
    seq = np.arange(1000, 1627)
    em.prompt(3, seq.tolist(), prompt_len=200)
    for (i, a) in enumerate(ka):
        target = seq[201 + 7 * i:208 + 7 * i].tolist()
        em.round(prompt_id=3, anchor_pos=200 + 7 * i, target_tok=target, draft_tok=[t if j < a else t + 1 for (j, t) in enumerate(target)], entropy_target=rng.random(7).tolist(), topk_ids=rng.integers(1, 5000, (7, 8)).tolist())
    em.close()
    raw = (d / "em.dprf").read_bytes()
    rep = json.loads(run("profile", str(d / "em.dprf"), "--json"))
    # draft and target must land in their own columns: k1 is the hand-computed share of rounds with a first hit
    assert abs(rep["summary"]["k1_pct"] - 100 * np.mean(np.array(ka) >= 1)) < 1e-6, rep["summary"]
    assert rep["header"]["flags"] == ["HAS_TOPK", "HAS_PROMPT_TOKENS"] and rep["prompt_copy"]["sequence_mismatches"] == 0, rep["header"]
    for form in ("npz", "jsonl.gz"):
        convert(str(d / "em.dprf"), str(d / f"em.{form}"))
        convert(str(d / f"em.{form}"), str(d / f"back.{form}.dprf"))
        assert (d / f"back.{form}.dprf").read_bytes() == raw, f"{form} round trip changed the trace"
    z = np.load(d / "em.npz")
    flat = dict(prompt_id=z["rounds"]["prompt_id"], anchor_pos=z["rounds"]["anchor_pos"], prompt_len=z["rounds"]["prompt_len"], prompt_ids=seq[None, :], target_tok=z["slots"]["target_tok"].reshape(60, 7), draft_tok=z["slots"]["draft_tok"].reshape(60, 7), topk_ids=z["topk"]["tok_id"].reshape(60, 7, 8))
    np.savez(d / "flat.npz", **flat)
    convert(str(d / "flat.npz"), str(d / "flat.dprf"))
    (a, b) = (rep["summary"], json.loads(run("profile", str(d / "flat.dprf"), "--json"))["summary"])
    assert (a["k1_pct"], a["EL"], a["rounds"]) == (b["k1_pct"], b["EL"], b["rounds"]), "flat named arrays lost acceptance"
    # a headerless NPZ without prompts still converts
    np.savez(d / "bare.npz", **{k: v for (k, v) in flat.items() if k != "prompt_ids"})
    convert(str(d / "bare.npz"), str(d / "bare.dprf"))
    assert json.loads(run("validate", str(d / "bare.dprf"), "--json"))["valid"], "NPZ without prompt_ids"
    # flat slot arrays (n * k,) and flat top-k tables (n * k, width) fold back into the same rounds
    np.savez(d / "fold.npz", prompt_id=flat["prompt_id"], anchor_pos=flat["anchor_pos"], prompt_len=flat["prompt_len"], target_tok=flat["target_tok"].ravel(), draft_tok=flat["draft_tok"].ravel(), topk_ids=flat["topk_ids"].reshape(-1, 8))
    convert(str(d / "fold.npz"), str(d / "fold.dprf"))
    assert (d / "fold.dprf").read_bytes() == (d / "bare.dprf").read_bytes(), "flat slot arrays must fold back into rounds"
    # a measured rank on an accepted slot survives emission and every file form
    em = TraceEmitter(str(d / "rank.dprf"), model_id="inkling-2-mini", drafter_id="emitter-check")
    em.round(prompt_id=0, anchor_pos=1, target_tok=[7, 8], draft_tok=[7, 9], draft_rank_of_target=[4, 2], target_rank_of_draft=[4, 9])
    em.close()
    raw = (d / "rank.dprf").read_bytes()
    assert read_dprf(str(d / "rank.dprf"))["slots"]["draft_rank_of_target"].tolist() == [4, 2], "a measured rank must be emitted"
    for form in ("npz", "jsonl.gz"):
        convert(str(d / "rank.dprf"), str(d / f"rank.{form}"))
        convert(str(d / f"rank.{form}"), str(d / f"rank_back.{form}.dprf"))
        assert (d / f"rank_back.{form}.dprf").read_bytes() == raw, f"{form} round trip lost the measured rank"
    # a trace that carries its own V curve keeps it through every form
    em = TraceEmitter(str(d / "curve.dprf"), model_id="inkling-2-mini", drafter_id="emitter-check", hw_profile_id=0, custom_v=[1.5] + [3.0 + 0.4 * r for r in range(1, 33)])
    em.round(prompt_id=0, anchor_pos=1, target_tok=[7, 7], draft_tok=[7, 8])
    em.close()
    raw = (d / "curve.dprf").read_bytes()
    for form in ("npz", "jsonl.gz"):
        convert(str(d / "curve.dprf"), str(d / f"curve.{form}"))
        convert(str(d / f"curve.{form}"), str(d / f"curve_back.{form}.dprf"))
        assert (d / f"curve_back.{form}.dprf").read_bytes() == raw, f"{form} round trip lost the V curve"
    assert "HAS_CUSTOM_V" in json.loads(run("validate", str(d / "curve.dprf"), "--json"))["header"]["flags"]
    # a k1 / E[L] summary prices only the baseline exactly; every per-round row says which bound it is
    (d / "summary.json").write_text(json.dumps({"k1_pct": 63.0682, "E7": 1.40625, "rounds": 352}))
    convert(str(d / "summary.json"), str(d / "summary.dprf"))
    rep = json.loads(run("profile", str(d / "summary.dprf"), "--json"))
    # both land within half a round of the quoted summary
    assert rep["header"]["flags"] == ["FROM_SUMMARY"] and abs(rep["summary"]["k1_pct"] - 63.0682) < 0.15 and abs(rep["summary"]["EL"] - 1.40625) < 0.01, rep["summary"]
    rows = {r["step"]: r for r in rep["whatif_hw"]["rows"]}
    assert rows["1_baseline"]["status"] == "measured" and {"2_static_k_star": "lower_bound", "3_oracle_dynamic_k": "upper_bound", "5_midverify_shed_oracle": "upper_bound"} == {s: rows[s]["status"] for s in ("2_static_k_star", "3_oracle_dynamic_k", "5_midverify_shed_oracle")}, rows.keys()
    assert not {"4_opt_tree", "6_m3_ot_maxblock", "7_top1_bucket_recovery"} & rows.keys(), rows.keys()


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="dprf-parity-") as tmp:
        d = Path(tmp)
        for width in (4, 0):
            rounds, slots, topk = synthetic(width)
            py, stream, packed = (d / f"{n}{width}.dprf" for n in ("py", "zig", "packed"))
            write_dprf(py, rounds, slots, topk=topk if width else None, model_id="synth-model", drafter_id="synth-drafter", vocab_size=2000, hw_profile_id=1, temp_target=0.7, top_p_target=0.95)
            subprocess.run([ZIG, "run", str(ROOT / "emitters/dprf_emit.zig"), "-O", "ReleaseSafe", "--", str(stream), str(width)], check=True, capture_output=True)
            run("pack", str(stream), "-o", str(packed))
            assert py.read_bytes() == packed.read_bytes(), f"NumPy file and Zig stream + pack differ (topk width {width})"
            report = run("profile", str(py), "--json")
            assert report == run("profile", str(packed), "--json"), "profile output differs between writers"
            rep = json.loads(report)
            assert rep["summary"]["EL"] == 1.5 and abs(rep["summary"]["k1_pct"] - 100 * 5 / 6) < 1e-6, rep["summary"]
            assert (rep["m3_sweep"]["mode"] == "topk_sweep") if width else rep["m3_sweep"] is None
            val = json.loads(run("validate", str(py), "--json"))
            assert val["valid"] and val["warnings"] == [] and read_header(py)["topk_width"] == width
            # a stream cut mid-frame yields every complete frame and reports the tail
            frame = 32 + 3 * (64 + 12 * width)
            cut = d / f"cut{width}.dprf"
            cut.write_bytes(stream.read_bytes()[: 192 + 5 * frame + 10])
            run("pack", str(cut), "-o", str(d / f"cut_packed{width}.dprf"))
            got = json.loads(run("validate", str(cut), "--json"))
            assert got["valid"] and got["header"]["n_rounds"] == 5 and got["header"]["truncated_tail_bytes"] == 10, got["header"]
            assert read_dprf(py)["slots"]["target_tok"].tolist() == slots["target_tok"].tolist()
        emitter(d)
    print(f"cross_lang_parity: ok (NumPy == Zig stream + pack, emitter round trips, {BIN.name})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
