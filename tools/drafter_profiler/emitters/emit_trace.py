"""Five-line trace emitter for a PyTorch or Zig eval harness, plus converters for JSONL, NPZ and
summary dumps. NumPy only; nothing here touches a model, a GPU or a dataset.

    from emit_trace import TraceEmitter                                                  # 1
    em = TraceEmitter("run.dprf", model_id="target-model", drafter_id="drafter-v1")       # 2
    em.prompt(0, prompt_ids, prompt_len=len(prompt_ids))                                 # 3  optional
    em.round(prompt_id=0, anchor_pos=282, target_tok=gold, draft_tok=draft,              # 4  per verified round
             topk_ids=top_ids, topk_draft_logp=d_logp, topk_target_logp=t_logp)
    em.close()                                                                           # 5

`round` takes one verified round: `target_tok` and `draft_tok` are required, every other per-slot
list (flat, one value per slot) and top-k table (`k x width`) is optional. What a harness cannot
measure is left out, and the profiler reports that signal as absent instead of reading a 0.
A path ending in .npz or .jsonl.gz writes the same trace in that form; `convert(SRC, DST)` moves
any of the forms into .dprf, the only one the profiler reads.

JSONL   one object per round with the `round` arguments as keys; a line with a "prompt" key
        declares a prompt ("prompt", "prompt_len", "prompt_ids").
NPZ     arrays named like the `round` arguments: round scalars (n,), slot fields (n, k) or
        (n * k,), top-k tables (n, k, width) or (n * k, width); prompt_ids (n_prompts, length),
        one row per distinct prompt_id in sorted order.
summary a JSON object with `k1` (or `k1_pct`), `EL` (or `E<k>`, which also sets `k` unless `k` is
        given) and `rounds` (default 10000). It becomes the trace with that k1 and E[L] that makes
        any per-round choice look its best, so every what-if row but the baseline and k = 1 is a bound.
"""
from __future__ import annotations

import gzip
import json
import re
import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
from dprf_emit import (  # noqa: E402
    FLAG_HAS_GUMBEL, FLAG_HAS_MIDPROBE, FLAG_HAS_PROMPT_TOKENS, FLAG_HAS_TOPK, FLAG_HAS_VOCAB_CLASS, FLAG_IS_TREE,
    ROUND_DT, S_ACCEPTED, S_AFTER_REJECT, S_FIRST_REJECT, S_IN_TOP128, S_IN_U384, SLOT_DT, SPAN_DT, TOPK_DT, read_dprf, write_dprf,
)

FLAG_FROM_SUMMARY = 1 << 9
FLOATS = ("p_target_tok", "p_draft_tok", "q_draft_tok", "q_target_tok", "entropy_target", "entropy_draft", "tvd_exact", "mid_reject_logit", "gumbel_margin")
ROUND_KEYS = ("prompt_id", "anchor_pos", "k_accepted", "verify_us", "draft_us", "round_flags", "shed_rows_post", "prompt_len")
HEADER_KEYS = ("model_id", "drafter_id", "vocab_size", "hw_profile_id", "temp_target", "top_p_target", "temp_draft", "top_p_draft")
TOPK_KEYS = (("topk_ids", "tok_id"), ("topk_target_logp", "target_logp_t1"), ("topk_draft_logp", "draft_logp_t1"))


def _column(values, k: int, dtype: str, default) -> np.ndarray:
    if values is None:
        return np.full(k, default, dtype)
    col = np.asarray(values, dtype=dtype).reshape(-1)
    assert len(col) == k, f"expected {k} values, got {len(col)}"
    return col


def _round_rec(target_tok, draft_tok, opt: dict) -> tuple[dict, np.ndarray, np.ndarray | None]:
    """One round: its scalar fields, its `k` slot records and its `(k, width)` top-k table."""
    (target, draft) = (np.asarray(x, dtype="<u4").reshape(-1) for x in (target_tok, draft_tok))
    k = len(target)
    assert 0 < k <= 16 and len(draft) == k, "draft_tok and target_tok need the same 1..16 values"
    ka = int(np.append(draft == target, False).argmin()) if opt.get("k_accepted") is None else int(opt["k_accepted"])
    assert 0 <= ka <= k, f"k_accepted {ka} outside 0..{k}"
    j = np.arange(k)
    parent = (j - 1).astype("<i2") if opt.get("parent_slot") is None else _column(opt["parent_slot"], k, "<i2", -1)
    # the verifier decides: a slot is accepted when it sits on the accepted path, whatever its token
    accepted = (j < ka) & (parent == j - 1)
    if opt.get("slot_flags") is None:
        flags = (S_ACCEPTED * accepted + S_FIRST_REJECT * (~accepted & (j == ka)) + S_AFTER_REJECT * (j > ka)).astype(np.uint8)
        flags += S_IN_TOP128 * _column(opt.get("in_top128"), k, "|u1", 0) + S_IN_U384 * _column(opt.get("in_u384"), k, "|u1", 0)
    else:
        flags = _column(opt["slot_flags"], k, "|u1", 0)
    s = np.zeros(k, SLOT_DT)
    for name in FLOATS:
        s[name] = _column(opt.get(name), k, "<f4", np.nan)
    for name in ("target_rank_of_draft", "tok_class_pair", "draft_rank_of_target"):
        s[name] = _column(opt.get(name), k, SLOT_DT.fields[name][0].str, 0)
    # an accepted proposal is rank 1 unless the harness measured where the sampled target ranked
    unranked = accepted & (draft == target) & (s["draft_rank_of_target"] == 0)
    s["draft_rank_of_target"] = np.where(unranked, 1, s["draft_rank_of_target"]).astype("<u4")
    (s["draft_tok"], s["target_tok"]) = (draft, target)
    (s["parent_slot"], s["slot_idx"], s["slot_flags"]) = (parent, j.astype("<u2"), flags)
    tk = None
    if opt.get("topk_ids") is not None:
        ids = np.asarray(opt["topk_ids"], dtype="<u4")
        assert ids.ndim == 2 and ids.shape[0] == k and 1 <= ids.shape[1] <= 256, "topk_ids is k x width"
        tk = np.zeros(ids.shape, TOPK_DT)
        tk["tok_id"] = ids
        for name, field in TOPK_KEYS[1:]:
            assert opt.get(name) is None or np.asarray(opt[name]).shape == ids.shape, f"{name} must match topk_ids"
            tk[field] = np.nan if opt.get(name) is None else np.asarray(opt[name], dtype="<f4")
    rec = {name: 0 if opt.get(name) is None else int(opt[name]) for name in ROUND_KEYS}
    rec["k_draft"], rec["k_accepted"] = (k, ka)
    return rec, s, tk


class TraceEmitter:
    """Collects rounds in memory and writes them once, as .dprf, .npz or .jsonl.gz."""

    def __init__(self, path=None, *, model_id, drafter_id, vocab_size=200058, hw_profile_id=1, temp_target=0.0, top_p_target=1.0, temp_draft=0.0, top_p_draft=1.0, custom_v=None, flags=0):
        self.path = path
        (self.header, self.flags) = (dict(model_id=model_id, drafter_id=drafter_id, vocab_size=vocab_size, hw_profile_id=hw_profile_id, temp_target=temp_target, top_p_target=top_p_target, temp_draft=temp_draft, top_p_draft=top_p_draft, custom_v=custom_v, flags=flags), flags)
        self.prompts: dict[int, tuple[int, list[int]]] = {}
        (self._recs, self._slots, self._topk) = ([], [], [])

    def prompt(self, prompt_id, token_ids, prompt_len) -> None:
        """Registers one prompt sequence (its prompt tokens first); optional."""
        ids = [int(t) for t in token_ids]
        assert 0 <= prompt_len <= len(ids), "prompt_len counts tokens inside token_ids"
        self.prompts[int(prompt_id)] = (int(prompt_len), ids)

    def round(self, prompt_id, anchor_pos, *, target_tok, draft_tok, **optional) -> None:
        """Adds one verified round; `optional` carries every other per-slot or per-round field."""
        opt = {**optional, "prompt_id": int(prompt_id), "anchor_pos": int(anchor_pos)}
        if opt.get("prompt_len") is None and int(prompt_id) in self.prompts:
            opt["prompt_len"] = self.prompts[int(prompt_id)][0]
        (rec, s, tk) = _round_rec(target_tok, draft_tok, opt)
        s["round_idx"] = len(self._recs)
        (self._recs.append(rec), self._slots.append(s))
        if tk is not None:
            self._topk.append(tk)

    def arrays(self) -> tuple[np.ndarray, np.ndarray, np.ndarray | None, np.ndarray | None, np.ndarray | None]:
        """`(rounds, slots, topk, spans, prompt_toks)` as the wire-format arrays."""
        rounds = np.zeros(len(self._recs), ROUND_DT)
        for name in ROUND_DT.names:
            if name != "slot_offset":
                rounds[name] = [r[name] for r in self._recs]
        rounds["slot_offset"] = np.cumsum(rounds["k_draft"], dtype=np.uint32) - rounds["k_draft"]
        slots = np.concatenate(self._slots) if self._slots else np.zeros(0, SLOT_DT)
        topk = np.concatenate(self._topk) if self._topk else None
        assert topk is None or len(topk) == len(slots), "top-k tables must be given for every round or for none"
        (spans, toks) = (None, None)
        if self.prompts:
            ids = sorted(self.prompts)
            (lens, seqs) = zip(*(self.prompts[p] for p in ids))
            spans = np.zeros(len(ids), SPAN_DT)
            (spans["prompt_id"], spans["prompt_len"], spans["total_len"]) = (ids, lens, [len(x) for x in seqs])
            spans["tok_offset"] = np.cumsum([0] + [len(x) for x in seqs])[:-1]
            toks = np.concatenate([np.asarray(x, dtype="<u4") for x in seqs])
        return rounds, slots, topk, spans, toks

    def close(self) -> int:
        """Writes the trace and returns its size in bytes."""
        assert self.path is not None, "this emitter has no output path"
        (rounds, slots, topk, spans, toks) = self.arrays()
        off_path = (slots["parent_slot"] != slots["slot_idx"].astype("<i2") - 1) & (slots["slot_idx"] > 0)
        tree = bool(len(slots) > 0 and off_path.any())
        content = FLAG_HAS_TOPK * (topk is not None) | FLAG_HAS_PROMPT_TOKENS * (spans is not None) | FLAG_IS_TREE * tree
        content |= FLAG_HAS_VOCAB_CLASS * bool((slots["tok_class_pair"] != 0).any()) | FLAG_HAS_MIDPROBE * bool(np.isfinite(slots["mid_reject_logit"]).any()) | FLAG_HAS_GUMBEL * bool(np.isfinite(slots["gumbel_margin"]).any())
        return write(self.path, rounds, slots, topk, spans, toks, header={**self.header, "flags": self.flags | content})


def write(path, rounds, slots, topk=None, spans=None, toks=None, *, header: dict) -> int:
    """Writes one trace in the form chosen by the path suffix; returns its size in bytes."""
    path = Path(path)
    header = {k: v for k, v in header.items() if v is not None}
    if path.suffix == ".dprf":
        return write_dprf(str(path), rounds, slots, custom_v=header.get("custom_v"), flags=header.get("flags", 0), topk=topk, spans=spans, prompt_toks=toks, **{k: v for k, v in header.items() if k in HEADER_KEYS})
    if path.suffix == ".npz":
        arrays = {"header": np.array(json.dumps(header)), "rounds": rounds, "slots": slots}
        arrays.update({name: x for (name, x) in (("topk", topk), ("spans", spans), ("prompt_toks", toks)) if x is not None})
        np.savez_compressed(path, **arrays)
    elif path.name.endswith(".jsonl.gz"):
        with gzip.open(path, "wt") as f:
            f.write(json.dumps({"trace": header}) + "\n")
            if spans is not None:
                for sp in spans:
                    f.write(json.dumps({"prompt": int(sp["prompt_id"]), "prompt_len": int(sp["prompt_len"]), "prompt_ids": toks[int(sp["tok_offset"]):int(sp["tok_offset"]) + int(sp["total_len"])].tolist()}) + "\n")
            for r in rounds:
                (off, k) = (int(r["slot_offset"]), int(r["k_draft"]))
                s = slots[off:off + k]
                obj = {name: int(r[name]) for name in ROUND_KEYS}
                obj.update({name: s[name].tolist() for name in SLOT_DT.names if name not in ("round_idx", "slot_idx", "reserved")})
                if topk is not None:
                    obj.update({name: topk[off:off + k][field].tolist() for (name, field) in TOPK_KEYS})
                f.write(json.dumps(obj) + "\n")
    else:
        raise ValueError(f"{path.name}: expected .dprf, .npz or .jsonl.gz")
    return path.stat().st_size


def _from_objects(header: dict | None, prompts, rounds) -> tuple:
    em = TraceEmitter(model_id="imported", drafter_id="imported")
    for (pid, ids, plen) in prompts:
        em.prompt(pid, ids, plen)
    for obj in rounds:
        em.round(obj.pop("prompt_id"), obj.pop("anchor_pos"), **obj)
    (r, s, tk, sp, toks) = em.arrays()
    return (r, s, tk, sp, toks, {k: v for (k, v) in (header or {"model_id": "imported", "drafter_id": "imported"}).items() if k in HEADER_KEYS + ("flags", "custom_v")})


def _load(src: Path) -> tuple:
    """`(rounds, slots, topk, spans, prompt_toks, header)` of a .dprf, .npz, .jsonl or .jsonl.gz trace."""
    if src.suffix == ".dprf":
        t = read_dprf(str(src))
        header = {k: t["header"][k] for k in HEADER_KEYS + ("flags",)}
        if t["header"]["custom_v_offset"]:
            with open(src, "rb") as f:
                f.seek(t["header"]["custom_v_offset"])
                header["custom_v"] = np.frombuffer(f.read(33 * 4), dtype="<f4").tolist()
        return t["rounds"], t["slots"], t.get("topk"), t.get("spans"), t.get("prompt_toks"), header
    if src.suffix == ".npz":
        z = np.load(src)
        if "header" in z:
            return z["rounds"], z["slots"], z["topk"] if "topk" in z else None, z["spans"] if "spans" in z else None, z["prompt_toks"] if "prompt_toks" in z else None, json.loads(str(z["header"]))
        skip = ("prompt_id", "anchor_pos", "target_tok", "draft_tok", "prompt_ids")
        # slot fields may arrive flat as (n * k,) and top-k tables as (n * k, width): both fold back
        # into one row per round, the shape every array is indexed with below
        (n, topk) = (len(z["prompt_id"]), tuple(name for (name, _) in TOPK_KEYS))
        k = z["target_tok"].size // max(n, 1)

        def folded(name: str, a: np.ndarray) -> np.ndarray:
            if name not in ROUND_KEYS and name != "prompt_ids" and a.shape[0] != n:
                return a.reshape(n, k, *a.shape[1:])
            return a.reshape(n, k, -1) if name in topk and a.ndim == 2 else a

        z = {name: folded(name, z[name]) for name in z.files}
        rows = sorted(set(int(x) for x in z["prompt_id"]))
        if "prompt_ids" in z:
            assert len(z["prompt_ids"]) == len(rows), "one prompt_ids row per distinct prompt_id, in sorted order"
        prompts = [(pid, z["prompt_ids"][r].tolist(), len(z["prompt_ids"][r])) for (r, pid) in enumerate(rows)] if "prompt_ids" in z else []
        rounds = [
            {"prompt_id": int(z["prompt_id"][i]), "anchor_pos": int(z["anchor_pos"][i]), "target_tok": z["target_tok"][i], "draft_tok": z["draft_tok"][i], **{name: z[name][i] for name in z if name not in skip}}
            for i in range(n)
        ]
        return _from_objects(None, prompts, rounds)
    with (gzip.open if src.name.endswith(".gz") else open)(src, "rt") as f:
        (header, prompts, rounds) = (None, [], [])
        for line in f:
            obj = json.loads(line)
            if "trace" in obj:
                header = obj["trace"]
            elif "prompt" in obj:
                prompts.append((obj["prompt"], obj["prompt_ids"], obj.get("prompt_len", len(obj["prompt_ids"]))))
            else:
                rounds.append(obj)
    return _from_objects(header, prompts, rounds)


def _summary(path: Path) -> tuple:
    """A k1 / E[L] summary as the trace that makes every per-round choice look its best."""
    obj = json.loads(path.read_text())
    k1 = float(obj["k1"]) if "k1" in obj else float(obj["k1_pct"]) / 100.0
    (el, k) = (None, int(obj.get("k", obj.get("K", 7))))
    for (key, value) in obj.items():
        if key in ("EL", "E[L]", "mean_accepted"):
            el = float(value)
        elif re.fullmatch(r"E(\d+)", key) and "k" not in obj and "K" not in obj:
            (el, k) = (float(value), int(key[1:]))
    assert el is not None, "the summary needs EL, E<k> or mean_accepted"
    n = int(obj.get("rounds", obj.get("n_rounds", 10_000)))
    assert 0.0 <= k1 <= 1.0 and k1 - 1e-9 <= el <= k1 * k + 1e-9, f"k1 {k1} and EL {el} cannot come from one drafter"
    # most spread-out k_accepted with this mean: nothing, one draft, or the whole block
    (n0, nk) = (round((1.0 - k1) * n), round((el - k1) / (k - 1) * n) if k > 1 else 0)
    n1 = n - n0 - nk
    assert min(n0, n1, nk) >= 0, f"rounds {n} is too few for k1 {k1} and EL {el}"
    em = TraceEmitter(model_id="summary", drafter_id=f"summary_k1_{(n1 + nk) / n:.6f}_EL_{(n1 + nk * k) / n:.6f}", flags=FLAG_FROM_SUMMARY)
    for (i, ka) in enumerate(np.repeat([0, 1, k], [n0, n1, nk])):
        em.round(0, i, target_tok=np.ones(k, "<u4"), draft_tok=np.where(np.arange(k) < ka, 1, 2).astype("<u4"))
    (r, s, tk, sp, toks) = em.arrays()
    return (r, s, tk, sp, toks, {**em.header, "flags": FLAG_FROM_SUMMARY})


def convert(src, dst, **ids) -> int:
    """Rewrites the trace `src` (.dprf, .npz, .jsonl, .jsonl.gz, or a summary .json) as `dst`; `ids` override the header."""
    (src, dst) = (Path(src), Path(dst))
    arrays = _summary(src) if src.suffix == ".json" else _load(src)
    return write(dst, *arrays[:5], header={**arrays[5], **ids})


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    print(f"{convert(sys.argv[1], sys.argv[2])} bytes -> {sys.argv[2]}")
