"""DPRF v1 sectioned emitter for NumPy evals.

`write_dprf` lays a trace out exactly like `drafter-deep-profiler pack`:
Header | RoundRec[] | SlotRec[] | TopKRec[] | PromptSpan[] | u32[] | f32[33], every section 64-byte
aligned. Unknown optionals stay NaN / 0; the profiler reports their coverage instead of reading 0.
"""
from __future__ import annotations

import struct

import numpy as np

ROUND_DT = np.dtype([("prompt_id", "<u4"), ("anchor_pos", "<u4"), ("slot_offset", "<u4"), ("k_draft", "<u2"), ("k_accepted", "<u2"), ("verify_us", "<u4"), ("draft_us", "<u4"), ("round_flags", "<u2"), ("shed_rows_post", "<u2"), ("prompt_len", "<u4")])
SLOT_DT = np.dtype([("round_idx", "<u4"), ("draft_tok", "<u4"), ("target_tok", "<u4"), ("target_rank_of_draft", "<u4"), ("draft_rank_of_target", "<u4"), ("p_target_tok", "<f4"), ("p_draft_tok", "<f4"), ("q_draft_tok", "<f4"), ("q_target_tok", "<f4"), ("entropy_target", "<f4"), ("entropy_draft", "<f4"), ("tvd_exact", "<f4"), ("mid_reject_logit", "<f4"), ("gumbel_margin", "<f4"), ("slot_idx", "<u2"), ("parent_slot", "<i2"), ("slot_flags", "u1"), ("tok_class_pair", "u1"), ("reserved", "<u2")])
TOPK_DT = np.dtype([("tok_id", "<u4"), ("target_logp_t1", "<f4"), ("draft_logp_t1", "<f4")])
SPAN_DT = np.dtype([("prompt_id", "<u4"), ("tok_offset", "<u4"), ("prompt_len", "<u4"), ("total_len", "<u4")])
HEADER_FMT = "<4sHHIIIIHHHHffffQQQQQQQQQQ32s32s"
HEADER_FIELDS = "magic version flags endian_bom header_bytes vocab_size n_prompts hw_profile_id max_k topk_width reserved0 temp_target top_p_target temp_draft top_p_draft n_rounds n_slots n_prompt_tokens rounds_offset slots_offset topk_offset prompt_spans_offset prompt_tokens_offset custom_v_offset reserved1 model_id drafter_id".split()
assert ROUND_DT.itemsize == 32 and SLOT_DT.itemsize == 64 and TOPK_DT.itemsize == 12 and SPAN_DT.itemsize == 16 and struct.calcsize(HEADER_FMT) == 192

FLAG_HAS_TOPK, FLAG_HAS_MIDPROBE, FLAG_HAS_GUMBEL, FLAG_HAS_VOCAB_CLASS = 1, 2, 4, 8
FLAG_IS_TREE, FLAG_IS_SAMPLED, FLAG_HAS_PROMPT_TOKENS, FLAG_STREAMING, FLAG_HAS_CUSTOM_V = 16, 32, 64, 128, 256
S_ACCEPTED, S_FIRST_REJECT, S_AFTER_REJECT, S_IN_TOP128, S_IN_U384 = 1, 2, 4, 32, 64


def _align64(n: int) -> int:
    return (n + 63) & ~63


def _name(s: str) -> bytes:
    return s.encode()[:32].ljust(32, b"\0")


def write_dprf(path: str, rounds: np.ndarray, slots: np.ndarray, *, model_id: str, drafter_id: str, vocab_size: int = 200058, hw_profile_id: int = 1, temp_target: float = 0.0, top_p_target: float = 1.0, temp_draft: float = 0.0, top_p_draft: float = 1.0, topk: np.ndarray | None = None, spans: np.ndarray | None = None, prompt_toks: np.ndarray | None = None, custom_v: np.ndarray | None = None, flags: int = 0) -> int:
    """Writes one sectioned trace and returns its size in bytes."""
    r = np.array(rounds, dtype=ROUND_DT)  # a copy, so slot_offset can be filled in below
    s = np.ascontiguousarray(slots, dtype=SLOT_DT)
    r["slot_offset"] = np.cumsum(r["k_draft"], dtype=np.uint32) - r["k_draft"]  # slots go round after round
    sections: list[tuple[bytes, int]] = []
    off = 192
    for arr in [r.tobytes(), s.tobytes()]:
        sections.append((arr, off))
        off = _align64(off + len(arr))
    topk_off, span_off, tok_off, custom_off, n_pr = 0, 0, 0, 0, 0
    if topk is not None:
        tk = np.ascontiguousarray(topk, dtype=TOPK_DT)
        assert len(tk) == len(s), "one top-k row group per slot"
        topk_off, flags = off, flags | FLAG_HAS_TOPK
        sections.append((tk.tobytes(), off))
        off = _align64(off + tk.nbytes)
    if spans is not None and prompt_toks is not None:
        sp = np.ascontiguousarray(spans, dtype=SPAN_DT)
        pt = np.ascontiguousarray(prompt_toks, dtype="<u4")
        assert all(sp["tok_offset"] + sp["total_len"] <= len(pt)) and all(sp["prompt_len"] <= sp["total_len"])
        span_off, tok_off, n_pr, flags = off, _align64(off + sp.nbytes), len(sp), flags | FLAG_HAS_PROMPT_TOKENS
        sections.append((sp.tobytes(), off))
        sections.append((pt.tobytes(), tok_off))
        off = _align64(tok_off + pt.nbytes)
    if custom_v is not None:
        cv = np.ascontiguousarray(custom_v, dtype="<f4")
        assert cv.shape == (33,)
        custom_off, flags = off, flags | FLAG_HAS_CUSTOM_V
        sections.append((cv.tobytes(), off))
    if temp_target > 0:
        flags |= FLAG_IS_SAMPLED
    hdr = struct.pack(HEADER_FMT, b"DPRF", 1, flags, 0x01020304, 192, vocab_size, n_pr or (int(r["prompt_id"].max()) + 1 if len(r) else 0), hw_profile_id, int(r["k_draft"].max()) if len(r) else 0, int(topk.shape[-1]) if topk is not None else 0, 0, temp_target, top_p_target, temp_draft, top_p_draft, len(r), len(s), len(prompt_toks) if prompt_toks is not None else 0, 192, sections[1][1], topk_off, span_off, tok_off, custom_off, 0, _name(model_id), _name(drafter_id))
    with open(path, "wb") as f:
        f.write(hdr)
        for blob, at in sections:
            f.seek(at)
            f.write(blob)
    return sections[-1][1] + len(sections[-1][0])


def read_header(path: str) -> dict:
    """Decoded header of a trace file."""
    with open(path, "rb") as f:
        vals = struct.unpack(HEADER_FMT, f.read(192))
    out = dict(zip(HEADER_FIELDS, vals))
    out["model_id"] = out["model_id"].split(b"\0")[0].decode()
    out["drafter_id"] = out["drafter_id"].split(b"\0")[0].decode()
    return out


def read_dprf(path: str) -> dict:
    """Arrays of a sectioned (non-streaming) trace, zero-copied from the file."""
    h = read_header(path)
    assert not h["flags"] & FLAG_STREAMING, "pack a streaming trace first: drafter-deep-profiler pack IN -o OUT"
    rounds = np.memmap(path, dtype=ROUND_DT, mode="r", offset=h["rounds_offset"], shape=(h["n_rounds"],))
    slots = np.memmap(path, dtype=SLOT_DT, mode="r", offset=h["slots_offset"], shape=(h["n_slots"],))
    out = {"header": h, "rounds": rounds, "slots": slots}
    if h["flags"] & FLAG_HAS_TOPK:
        w = h["topk_width"]
        out["topk"] = np.memmap(path, dtype=TOPK_DT, mode="r", offset=h["topk_offset"], shape=(h["n_slots"], w))
    if h["flags"] & FLAG_HAS_PROMPT_TOKENS:
        out["spans"] = np.memmap(path, dtype=SPAN_DT, mode="r", offset=h["prompt_spans_offset"], shape=(h["n_prompts"],))
        out["prompt_toks"] = np.memmap(path, dtype="<u4", mode="r", offset=h["prompt_tokens_offset"], shape=(h["n_prompt_tokens"],))
    return out
